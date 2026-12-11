// SPDX-License-Identifier: Apache-2.0
use super::*;

/// The plugin.toml of a key-only plugin that registers one unsafe key, as
/// the vendor ships it.
pub(crate) const FORCE_LOAD: &str = r#"
schema = 1
name = "force-module-load"
version = "1.0.0"
description = "Registers [unsafe] force_module_load"

[keys."unsafe.force_module_load"]
type = "bool"
default = false
description = "Load every module without the modversions and vermagic checks"
selects = ["core/force_module_load"]
suffix = "forceload"
effects = ["module_versions_ignored", "module_signatures_invalid"]
banner = ["Modversions and vermagic checks are disabled.", "Use this build only on devices that need it."]
doc = "README.md"
since = "1.0.0"
"#;

fn manifest(text: &str) -> Manifest {
    toml::from_str(text).unwrap()
}

fn problems_of(text: &str) -> Vec<String> {
    let manifest = manifest(text);
    let table: toml::Table = text.parse().unwrap();
    let run_keys: Vec<&str> = ["permission", "timeout"]
        .into_iter()
        .filter(|k| table.contains_key(*k))
        .collect();
    manifest_problems(&manifest, table.contains_key("entry"), &run_keys)
}

fn source(plugin: &str, from: &str) -> KeySource {
    KeySource {
        plugin: plugin.to_string(),
        from: from.to_string(),
        commit: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        dir: format!("plugins/{plugin}"),
        vendor: from.strip_prefix("vendor:").map(str::to_string),
    }
}

pub(crate) fn force_load_registry() -> Registry {
    Registry::of(&[(
        manifest(FORCE_LOAD),
        source("force-module-load", "vendor:lunar"),
    )])
    .unwrap()
}

fn profile(text: &str) -> crate::config::Profile {
    crate::config::extends::parse(&format!("name = \"p\"\nsource = \"android14-6.1\"\n{text}"))
        .unwrap()
}

fn checked(text: &str, registry: &Registry) -> Result<CheckedKeys, ConfigError> {
    let mut profile = profile(text);
    check_profile_with(&mut profile, registry)?;
    Ok(profile.checked_keys().unwrap().clone())
}

/// `text` with the first line that contains `pattern` removed.
fn without(text: &str, pattern: &str) -> String {
    let mut removed = false;
    text.lines()
        .filter(|line| {
            if !removed && line.contains(pattern) {
                removed = true;
                return false;
            }
            true
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

fn joined(problems: &[String]) -> String {
    problems.join("\n")
}

#[test]
fn the_vendor_plugin_keeps_the_contract() {
    assert_eq!(problems_of(FORCE_LOAD), Vec::<String>::new());
    let parsed = manifest(FORCE_LOAD);
    assert!(!parsed.runs());
    assert_eq!(
        parsed.effective_permission(),
        super::super::Permission::None
    );
}

#[test]
fn an_unsafe_key_needs_suffix_effects_and_selects() {
    for (line, wanted) in [
        ("suffix =", "needs suffix"),
        ("effects =", "needs effects"),
        ("selects =", "selects at least one feature"),
        ("description = \"Load", "missing field `description`"),
    ] {
        let text = without(FORCE_LOAD, line);
        let found = match toml::from_str::<Manifest>(&text) {
            Ok(_) => joined(&problems_of(&text)),
            Err(err) => err.to_string(),
        };
        assert!(found.contains(wanted), "{line}: {found}");
    }
}

#[test]
fn an_unsafe_key_is_a_false_bool_of_the_profile() {
    for (from, to, wanted) in [
        ("type = \"bool\"", "type = \"string\"", "is a bool"),
        ("default = false", "default = true", "defaults to false"),
        (
            "default = false",
            "default = false\nlayers = [\"profile\", \"soc\"]",
            "written only in a profile",
        ),
        (
            "suffix = \"forceload\"",
            "suffix = \"Force-Load\"",
            "lower-case letters and digits",
        ),
        (
            "suffix = \"forceload\"",
            "suffix = \"averyveryverylongsuffix\"",
            "1 to 16",
        ),
        (
            "effects = [\"module_versions_ignored\", \"module_signatures_invalid\"]",
            "effects = [\"module_versions_ignored\", \"module_versions_ignored\"]",
            "more than once",
        ),
    ] {
        let text = FORCE_LOAD.replace(from, to);
        assert_ne!(text, FORCE_LOAD);
        let found = joined(&problems_of(&text));
        assert!(found.contains(wanted), "{to}: {found}");
    }
    // An effect lunar does not know does not parse.
    let text = FORCE_LOAD.replace("\"module_signatures_invalid\"", "\"anything\"");
    assert!(toml::from_str::<Manifest>(&text).is_err());
}

#[test]
fn only_profile_soc_and_oem_files_write_keys() {
    let key = |layers: &str| {
        format!(
            "schema = 1\nname = \"tune\"\nversion = \"1.0.0\"\ntable = \"tune\"\n\n[keys.\"tune.names\"]\ntype = \"list\"\nlayers = {layers}\ndescription = \"Names\"\nsince = \"1.0.0\"\n"
        )
    };
    assert_eq!(
        problems_of(&key("[\"profile\", \"soc\", \"oem\"]")),
        Vec::<String>::new()
    );
    for (layers, wanted) in [
        ("[\"device\"]", "the device layer cannot write them yet"),
        ("[\"stock\"]", "the stock layer cannot write them yet"),
        ("[\"soc\", \"soc\"]", "layers lists soc more than once"),
        ("[]", "layers must not be empty"),
    ] {
        let found = joined(&problems_of(&key(layers)));
        assert!(found.contains(wanted), "{layers}: {found}");
    }
    let manifest = manifest(&key("[\"soc\"]"));
    assert_eq!(manifest.keys["tune.names"].layers(), [KeyLayer::Soc]);
    let manifest = super::super::Manifest {
        keys: BTreeMap::from([(
            "tune.names".to_string(),
            KeySpec {
                layers: None,
                ..manifest.keys["tune.names"].clone()
            },
        )]),
        ..manifest
    };
    assert_eq!(manifest.keys["tune.names"].layers(), [KeyLayer::Profile]);
}

#[test]
fn banner_lines_are_short_printable_ascii() {
    for (banner, wanted) in [
        ("[\"a\", \"b\", \"c\", \"d\"]", "more than 3 lines"),
        ("[\"caf\u{e9}\"]", "printable ASCII"),
        ("[\"\"]", "1 to 60"),
        (
            "[\"0123456789012345678901234567890123456789012345678901234567890\"]",
            "60",
        ),
    ] {
        let text = FORCE_LOAD.replace(
            "banner = [\"Modversions and vermagic checks are disabled.\", \"Use this build only on devices that need it.\"]",
            &format!("banner = {banner}"),
        );
        let found = joined(&problems_of(&text));
        assert!(found.contains(wanted), "{banner}: {found}");
    }
}

#[test]
fn only_unsafe_keys_carry_suffix_effects_and_banner() {
    let text = r#"
schema = 1
name = "tune"
version = "1.0.0"
table = "tune"

[keys."tune.level"]
type = "int"
description = "Level"
suffix = "x"
effects = ["module_versions_ignored"]
banner = ["b"]
"#;
    let found = joined(&problems_of(text));
    for key in ["suffix", "effects", "banner"] {
        assert!(
            found.contains(&format!("{key} is only for keys of [unsafe]")),
            "{found}"
        );
    }
}

#[test]
fn tables_and_key_names_follow_the_rules() {
    let base = |table: &str, key: &str| {
        format!(
            "schema = 1\nname = \"t\"\nversion = \"1.0.0\"\n{table}\n[keys.\"{key}\"]\ntype = \"bool\"\ndescription = \"d\"\nsince = \"1.0.0\"\n"
        )
    };
    let found = joined(&problems_of(&base("table = \"patches\"", "patches.block")));
    assert!(found.contains("a key lunar reads itself"), "{found}");
    let found = joined(&problems_of(&base("", "other.key")));
    assert!(found.contains("write table = \"other\""), "{found}");
    let found = joined(&problems_of(&base("table = \"mine\"", "unsafe_key")));
    assert!(found.contains("\"<table>.<name>\""), "{found}");
    let found = joined(&problems_of(&base("table = \"mine\"", "unsafe.x")));
    assert!(found.contains("has no key in [keys]"), "{found}");
    assert!(problems_of(&base("table = \"mine\"", "mine.on")).is_empty());
}

#[test]
fn a_plugin_without_entry_registers_keys_and_runs_nothing() {
    let none = "schema = 1\nname = \"t\"\nversion = \"1.0.0\"\n";
    assert!(joined(&problems_of(none)).contains("[entry] is missing"));
    let text = format!("{FORCE_LOAD}\n").replace(
        "description = \"Registers",
        "permission = \"host\"\ntimeout = 5\ndescription = \"Registers",
    );
    let found = joined(&problems_of(&text));
    assert!(found.contains("permission needs an [entry]"), "{found}");
    assert!(found.contains("timeout needs an [entry]"), "{found}");
    let text = FORCE_LOAD.replace(
        "description = \"Registers",
        "permission = \"none\"\ndescription = \"Registers",
    );
    assert!(joined(&problems_of(&text)).contains("permission \"none\" is not written"));
}

#[test]
fn two_unsafe_keys_of_one_plugin_have_two_suffixes() {
    let text = format!(
        "{FORCE_LOAD}\n[keys.\"unsafe.other\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"core/other\"]\nsuffix = \"forceload\"\neffects = [\"module_signatures_invalid\"]\n"
    );
    assert!(joined(&problems_of(&text)).contains("also the suffix of"));
}

#[test]
fn two_plugins_of_one_key_conflict() {
    let other = FORCE_LOAD.replace("force-module-load", "other");
    let err = Registry::of(&[
        (
            manifest(FORCE_LOAD),
            source("force-module-load", "vendor:lunar"),
        ),
        (manifest(&other), source("other", "project")),
    ])
    .unwrap_err();
    assert_eq!(err.details.code, Some("plugin.key_conflict"));
    assert!(err.to_string().contains("force-module-load"), "{err}");
    // Two unsafe keys with one suffix in two plugins conflict too.
    let renamed = other.replace("unsafe.force_module_load", "unsafe.other_key");
    let err = Registry::of(&[
        (
            manifest(FORCE_LOAD),
            source("force-module-load", "vendor:lunar"),
        ),
        (manifest(&renamed), source("other", "project")),
    ])
    .unwrap_err();
    assert_eq!(err.details.code, Some("plugin.key_conflict"));
    assert!(err.to_string().contains("forceload"), "{err}");
}

#[test]
fn a_key_no_plugin_registers_fails_the_profile() {
    // The guard of a missing plugin: without its registry entry the key is
    // unknown, never skipped.
    let err = checked("[unsafe]\nforce_module_load = true\n", &Registry::default()).unwrap_err();
    assert_eq!(err.details.code, Some("config.invalid"));
    let text = err.to_string();
    assert!(
        text.contains("no plugin registers this unsafe key"),
        "{text}"
    );
    assert!(text.contains("profiles/p.toml:4"), "{text}");
    let err = checked("[tune]\nlevel = 1\n", &Registry::default()).unwrap_err();
    assert!(err.to_string().contains("no plugin claims it"), "{err}");
}

#[test]
fn an_unlocked_plugin_points_at_the_lock() {
    let mut registry = Registry::default();
    registry.add_unlocked(&manifest(FORCE_LOAD), "lunar.lock does not lock it");
    let err = checked("[unsafe]\nforce_module_load = true\n", &registry).unwrap_err();
    assert!(
        err.to_string().contains("lunar.lock does not lock it"),
        "{err}"
    );
    assert_eq!(err.details.next, ["lunar vendor lock"]);
}

#[test]
fn values_are_checked_against_the_registered_type() {
    let err = checked(
        "[unsafe]\nforce_module_load = \"yes\"\n",
        &force_load_registry(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("a bool"), "{err}");
}

#[test]
fn an_unsafe_key_that_is_on_carries_its_contract() {
    let keys = checked(
        "[unsafe]\nforce_module_load = true\n",
        &force_load_registry(),
    )
    .unwrap();
    assert_eq!(keys.unsafe_names(), ["force_module_load"]);
    assert_eq!(keys.suffixes(), ["forceload"]);
    assert_eq!(keys.selects, ["core/force_module_load"]);
    assert_eq!(
        keys.effects().into_iter().collect::<Vec<_>>(),
        [
            Effect::ModuleVersionsIgnored,
            Effect::ModuleSignaturesInvalid
        ]
    );
    let key = &keys.unsafe_keys[0];
    assert_eq!(key.plugin, "force-module-load");
    assert_eq!(key.from, "vendor:lunar");
    assert_eq!(
        key.doc.as_deref(),
        Some("plugins/force-module-load/README.md")
    );
    assert!(key.warning().contains("force_module_load"));
    assert!(
        key.warning()
            .ends_with("see plugins/force-module-load/README.md")
    );

    let off = checked(
        "[unsafe]\nforce_module_load = false\n",
        &force_load_registry(),
    )
    .unwrap();
    assert!(off.unsafe_keys.is_empty() && off.selects.is_empty());
    assert_eq!(off.values.len(), 1);
}

#[test]
fn a_profile_that_writes_keys_is_unusable_until_checked() {
    let written = profile("[unsafe]\nforce_module_load = true\n");
    let err = written.checked_keys().unwrap_err();
    assert!(err.to_string().contains("were not checked"), "{err}");
    assert!(profile("").checked_keys().unwrap().unsafe_keys.is_empty());
}

#[test]
fn the_last_file_of_the_chain_wins() {
    let base = profile("[unsafe]\nforce_module_load = true\n");
    let child = profile("[unsafe]\nforce_module_load = false\n");
    let lines = |_offset: usize| Some(3);
    let files = [
        KeyFile {
            file: "profiles/base.toml".to_string(),
            layer: KeyLayer::Profile,
            keys: &base.raw_keys(),
            tables: Vec::new(),
            line: &lines,
        },
        KeyFile {
            file: "profiles/child.toml".to_string(),
            layer: KeyLayer::Profile,
            keys: &child.raw_keys(),
            tables: Vec::new(),
            line: &lines,
        },
    ];
    let keys = check(&files, &force_load_registry()).unwrap();
    assert!(keys.unsafe_keys.is_empty());
    assert_eq!(
        keys.values[0].origins,
        ["profiles/base.toml:3", "profiles/child.toml:3"]
    );
}

#[test]
fn an_empty_table_that_nobody_claims_is_an_error() {
    let found = checked("[typo]\n", &force_load_registry()).unwrap_err();
    assert!(
        found
            .to_string()
            .contains(":3: [typo]: lunar does not read [typo] and no plugin claims it"),
        "{found}"
    );
    // Its keys are reported one by one instead.
    let found = checked("[typo]\nx = 1\n", &force_load_registry()).unwrap_err();
    assert_eq!(found.problems.len(), 1, "{:?}", found.problems);
}

#[test]
fn forced_loading_in_the_config_needs_its_key() {
    let on = checked(
        "[unsafe]\nforce_module_load = true\n",
        &force_load_registry(),
    )
    .unwrap()
    .unsafe_keys;
    let set = "CONFIG_MODULES=y\nCONFIG_MODULE_FORCE_LOAD=y\n";
    let unset = "CONFIG_MODULES=y\n# CONFIG_MODULE_FORCE_LOAD is not set\n";
    // The guard of a feature that turns forced loading on by itself.
    let err = check_force_load(set, &[]).unwrap_err();
    assert!(err.to_string().starts_with("E-UNSAFE-CONFIG"), "{err}");
    let err = check_force_load(unset, &on).unwrap_err();
    assert!(err.to_string().contains("force_module_load"), "{err}");
    assert!(check_force_load(set, &on).is_ok());
    assert!(check_force_load(unset, &[]).is_ok());
    // A key without the effect does not cover the option.
    let mut other = on.clone();
    other[0].effects = vec![Effect::ModuleSignaturesInvalid];
    assert!(check_force_load(set, &other).is_err());
}

#[test]
fn a_build_record_keeps_the_contract() {
    let keys = checked(
        "[unsafe]\nforce_module_load = true\n",
        &force_load_registry(),
    )
    .unwrap()
    .unsafe_keys;
    let names = vec!["force_module_load".to_string()];
    let effects: Vec<String> = ["module_versions_ignored", "module_signatures_invalid"]
        .map(String::from)
        .to_vec();
    assert!(record_problems(&names, &effects, &keys).is_empty());
    // An older build lists the name without the key.
    assert!(joined(&record_problems(&names, &[], &[])).contains("older lunar"));
    // Effects without a key that has them: package and verify would
    // disagree on whether the build is unsafe.
    let found = joined(&record_problems(&[], &effects[..1], &[]));
    assert!(found.contains("not the union"), "{found}");
    let found = joined(&record_problems(&names, &effects[..1], &keys));
    assert!(found.contains("not the union"), "{found}");
    let mut bad = keys.clone();
    bad[0].suffix = "../x".to_string();
    bad[0].banner = vec!["caf\u{e9}".to_string()];
    let found = joined(&record_problems(&names, &effects, &bad));
    assert!(
        found.contains("suffix") && found.contains("ASCII"),
        "{found}"
    );
    assert!(joined(&record_problems(&[], &effects, &keys)).contains("unsafe does not list"));
    // The name goes into the installer script.
    let mut odd = keys.clone();
    odd[0].key = "x';\nreboot".to_string();
    let found = joined(&record_problems(&[odd[0].key.clone()], &effects, &odd));
    assert!(found.contains("is not a key name"), "{found}");
}

#[test]
fn key_values_round_trip() {
    for value in [
        toml::Value::Boolean(true),
        toml::Value::Integer(-3),
        toml::Value::String("a".to_string()),
        toml::Value::Array(vec![toml::Value::String("x".to_string())]),
    ] {
        let parsed = KeyValue::from_toml(&value).unwrap();
        assert_eq!(parsed.to_toml(), value);
    }
    assert!(KeyValue::from_toml(&toml::Value::Float(1.0)).is_err());
}

/// A feature manifest with `marker` as its `[unsafe]` table (empty: none).
fn feature_manifest(marker: &str) -> String {
    format!(
        "name = \"F\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nbranches = [\"android14-6.1\"]\nmodes = [\"builtin\"]\n{marker}"
    )
}

const FORCE_MARKER: &str = "[unsafe]\nkey = \"force_module_load\"\neffects = [\"module_versions_ignored\", \"module_signatures_invalid\"]\n";

/// An index in memory: the root vendor, the members `(id, namespace,
/// requires)` and the features `(id, manifest text)`.
fn index_of(features: &[(&str, String)], members: &[(&str, &str, &[&str])]) -> VendorIndex {
    let mut index = VendorIndex::default();
    index.vendors = crate::build::index::test_vendors(members);
    for (id, text) in features {
        let feature = crate::build::index::IndexedFeature {
            id: id.to_string(),
            texts: [(
                crate::build::feature::MANIFEST_FILE.to_string(),
                text.clone(),
            )]
            .into(),
            paths: Vec::new(),
            aliases: Vec::new(),
            visibility: None,
            facts: Default::default(),
        };
        index.features.insert(id.to_string(), feature);
    }
    index
}

fn selects_error(registry: &Registry, index: &VendorIndex) -> String {
    joined(&registry.check_selects(index).unwrap_err().problems)
}

#[test]
fn unsafe_keys_select_only_the_features_marked_for_them() {
    let index = index_of(
        &[
            ("core/force_module_load", feature_manifest(FORCE_MARKER)),
            ("core/plain", feature_manifest("")),
            (
                "core/other_marked",
                feature_manifest(&FORCE_MARKER.replace("force_module_load", "other")),
            ),
        ],
        &[],
    );
    // The marker parses: the checks below test the marker, not a broken file.
    assert!(unsafe_marker(&index, "core/force_module_load").is_some());
    assert!(unsafe_marker(&index, "core/plain").is_none());
    force_load_registry().check_selects(&index).unwrap();
    for target in ["core/plain", "core/other_marked"] {
        let registry = Registry::of(&[(
            manifest(&FORCE_LOAD.replace("core/force_module_load", target)),
            source("force-module-load", "vendor:lunar"),
        )])
        .unwrap();
        let found = selects_error(&registry, &index);
        assert!(
            found.starts_with("E-UNSAFE-DIRECT ")
                && found.contains("must say [unsafe] key = \"force_module_load\""),
            "{found}"
        );
    }
    // A key that is not unsafe cannot select a marked feature either.
    let claimed = manifest(
        "schema = 1\nname = \"tune\"\nversion = \"1.0.0\"\ntable = \"tune\"\n[keys.\"tune.on\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"core/force_module_load\"]\nsince = \"1.0.0\"\n",
    );
    let registry = Registry::of(&[(claimed, source("tune", "vendor:lunar"))]).unwrap();
    let found = selects_error(&registry, &index);
    assert!(
        found.starts_with("E-UNSAFE-DIRECT ")
            && found.contains("only the key unsafe.force_module_load may select"),
        "{found}"
    );
}

#[test]
fn an_unsafe_key_declares_every_effect_of_the_features_it_selects() {
    let index = index_of(
        &[("core/force_module_load", feature_manifest(FORCE_MARKER))],
        &[],
    );
    // A project plugin that re-registers the key cannot drop an effect.
    let weaker = FORCE_LOAD.replace(
        "effects = [\"module_versions_ignored\", \"module_signatures_invalid\"]",
        "effects = [\"module_signatures_invalid\"]",
    );
    assert_ne!(weaker, FORCE_LOAD);
    let registry =
        Registry::of(&[(manifest(&weaker), source("force-module-load", "project"))]).unwrap();
    let found = selects_error(&registry, &index);
    assert!(
        found.contains("has the effects module_versions_ignored, which the key does not declare"),
        "{found}"
    );
    // The marker's own effects follow the fixed list.
    assert!(joined(&effect_problems(&[])).contains("at least one effect"));
    assert!(joined(&effect_problems(&["other".to_string()])).contains("is not an effect"));
    let twice = [
        "module_versions_ignored".to_string(),
        "module_versions_ignored".to_string(),
    ];
    assert!(joined(&effect_problems(&twice)).contains("more than once"));
}

#[test]
fn a_vendor_plugin_selects_downwards_and_an_unsafe_key_only_its_own_vendor() {
    let members: &[(&str, &str, &[&str])] = &[("lunar-acme", "oems/acme", &["lunar"])];
    let index = index_of(
        &[
            ("core/force_module_load", feature_manifest(FORCE_MARKER)),
            ("oems/acme/force", feature_manifest(FORCE_MARKER)),
            ("core/plain", feature_manifest("")),
            ("oems/acme/plain", feature_manifest("")),
        ],
        members,
    );
    let unsafe_key = |target: &str, from: &str| {
        Registry::of(&[(
            manifest(&FORCE_LOAD.replace("core/force_module_load", target)),
            source("force-module-load", from),
        )])
        .unwrap()
    };
    let tune_key = |target: &str, from: &str| {
        let text = format!(
            "schema = 1\nname = \"tune\"\nversion = \"1.0.0\"\ntable = \"tune\"\n[keys.\"tune.on\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"{target}\"]\nsince = \"1.0.0\"\n"
        );
        Registry::of(&[(manifest(&text), source("tune", from))]).unwrap()
    };
    // An unsafe key of a vendor's plugin selects its own vendor's features
    // only, neither upwards nor downwards.
    for (target, from, theirs, own) in [
        ("oems/acme/force", "vendor:lunar", "lunar-acme", "lunar"),
        (
            "core/force_module_load",
            "vendor:lunar-acme",
            "lunar",
            "lunar-acme",
        ),
    ] {
        let found = selects_error(&unsafe_key(target, from), &index);
        assert!(
            found.contains(&format!(
                "selects {target} of vendor {theirs}; an unsafe key of a vendor's plugin selects only that vendor's ({own}) features"
            )),
            "{found}"
        );
    }
    unsafe_key("oems/acme/force", "vendor:lunar-acme")
        .check_selects(&index)
        .unwrap();
    // Other keys select downwards, as a feature's requires do.
    tune_key("core/plain", "vendor:lunar-acme")
        .check_selects(&index)
        .unwrap();
    let found = selects_error(&tune_key("oems/acme/plain", "vendor:lunar"), &index);
    assert!(
        found.contains(
            "selects oems/acme/plain of vendor lunar-acme, which vendor lunar does not require"
        ),
        "{found}"
    );
    // The project's own plugins select any feature.
    unsafe_key("oems/acme/force", "project")
        .check_selects(&index)
        .unwrap();
}

#[test]
fn every_key_names_the_plugin_version_that_added_it() {
    assert!(problems_of(FORCE_LOAD).is_empty());
    let found = joined(&problems_of(&without(FORCE_LOAD, "since =")));
    assert!(found.contains("since is missing"), "{found}");
    let found = joined(&problems_of(
        &FORCE_LOAD.replace("since = \"1.0.0\"", "since = \"1.0\""),
    ));
    assert!(found.contains("must be a version N.N.N"), "{found}");
    let found = joined(&problems_of(
        &FORCE_LOAD.replace("since = \"1.0.0\"", "since = \"1.2.0\""),
    ));
    assert!(found.contains("newer than the plugin's version"), "{found}");
    // A version lunar cannot compare leaves only the format check.
    let found = problems_of(&FORCE_LOAD.replace("version = \"1.0.0\"", "version = \"beta\""));
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_doc_path_has_no_control_characters() {
    let found = joined(&problems_of(
        &FORCE_LOAD.replace("doc = \"README.md\"", "doc = \"README.md\\nwarning: none\""),
    ));
    assert!(found.contains("control characters"), "{found}");
}

/// The registry of plugin `plugin` of vendor `lunar` with the bool key
/// `t.on` that selects `target`.
fn bool_key_registry(plugin: &str, target: &str) -> Registry {
    let text = bool_key_text(plugin, target);
    Registry::of(&[(manifest(&text), source(plugin, "vendor:lunar"))]).unwrap()
}

/// The plugin.toml of `plugin` with the bool key `t.on` that selects `target`.
fn bool_key_text(plugin: &str, target: &str) -> String {
    format!(
        "schema = 1\nname = \"{plugin}\"\nversion = \"1.0.0\"\ntable = \"t\"\n[keys.\"t.on\"]\ntype = \"bool\"\ndefault = false\ndescription = \"d\"\nselects = [\"{target}\"]\nsince = \"1.0.0\"\n"
    )
}

#[test]
fn a_key_selects_no_feature_that_names_another_plugin() {
    let mut index = index_of(
        &[
            ("core/bound", feature_manifest("")),
            ("core/plain", feature_manifest("")),
        ],
        &[],
    );
    index
        .bindings
        .insert("core/bound".to_string(), "x".to_string());
    index
        .plugins
        .push(declared_plugin("lunar", "x", "plugins/x"));
    // Plugin y's key selects a feature that names plugin x.
    let found = selects_error(&bool_key_registry("y", "core/bound"), &index);
    assert!(
        found.contains(
            "selects core/bound, which names plugin x; a key selects only features that name its plugin or name none"
        ),
        "{found}"
    );
    // A feature that names no plugin, or names the key's own plugin.
    bool_key_registry("y", "core/plain")
        .check_selects(&index)
        .unwrap();
    bool_key_registry("x", "core/bound")
        .check_selects(&index)
        .unwrap();
    // A project plugin of that name overrides the vendor's.
    let project = Registry::of(&[(
        manifest(&bool_key_text("x", "core/bound")),
        source("x", "project"),
    )])
    .unwrap();
    project.check_selects(&index).unwrap();
}

/// The plugin `name` that `vendor` declares at `path`, without plugin.toml.
fn declared_plugin(vendor: &str, name: &str, path: &str) -> crate::build::index::IndexedPlugin {
    crate::build::index::IndexedPlugin {
        vendor: vendor.to_string(),
        name: name.to_string(),
        path: path.to_string(),
        bytes: None,
        hooks: Vec::new(),
    }
}

#[test]
fn a_key_of_a_plugin_named_like_the_bound_one_of_another_vendor_does_not_select_it() {
    let members: &[(&str, &str, &[&str])] = &[("lunar-x", "oems/x", &["lunar"])];
    let mut index = index_of(&[("core/bound", feature_manifest(""))], members);
    index
        .bindings
        .insert("core/bound".to_string(), "x".to_string());
    index
        .plugins
        .push(declared_plugin("lunar", "x", "plugins/x"));
    index
        .plugins
        .push(declared_plugin("lunar-x", "x", "oems/x/plugins/x"));
    let text = "schema = 1\nid = \"v0\"\nname = \"v0\"\nnamespace = \"v0\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";
    index
        .featureless
        .push(crate::build::vendor_graph::FeaturelessVendor {
            id: "v0".to_string(),
            url: "https://example.com/v0.git".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            manifest: crate::build::vendor_manifest::VendorManifest::parse(text).unwrap(),
            plugins: Vec::new(),
            absent: Vec::new(),
        });
    let key = |vendor: &str, dir: &str| {
        let mut from = source("x", &format!("vendor:{vendor}"));
        from.dir = dir.to_string();
        Registry::of(&[(manifest(&bool_key_text("x", "core/bound")), from)]).unwrap()
    };
    // A member's plugin x and the plugin x of a vendor without features
    // carry the bound name, but core/bound's vendor declares neither; nor
    // does it declare a plugin x at another directory of its own.
    for (vendor, dir) in [
        ("lunar-x", "oems/x/plugins/x"),
        ("v0", "plugins/x"),
        ("lunar", "extra/x"),
    ] {
        let found = selects_error(&key(vendor, dir), &index);
        assert!(
            found.contains("selects core/bound, which names plugin x"),
            "{vendor}: {found}"
        );
    }
    // The plugin x that lunar declares at plugins/x selects it.
    key("lunar", "plugins/x").check_selects(&index).unwrap();
}

#[test]
fn a_bool_key_selects_its_features_only_when_turned_on() {
    let registry = bool_key_registry("y", "core/plain");
    let off = checked("", &registry).unwrap();
    assert!(off.selects.is_empty(), "{:?}", off.selects);
    let off = checked("[t]\non = false\n", &registry).unwrap();
    assert!(off.selects.is_empty(), "{:?}", off.selects);
    let on = checked("[t]\non = true\n", &registry).unwrap();
    assert_eq!(on.selects, ["core/plain"]);
}
