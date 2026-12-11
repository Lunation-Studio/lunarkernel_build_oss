// SPDX-License-Identifier: Apache-2.0
//! Feature relations through real v2 definitions, fragment rendering and
//! planning. These fixtures need neither vendor credentials nor kernel trees.

use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::feature::{self, PlannedFeature};
use lunar_core::build::index::VendorIndex;
use lunar_core::build::kconfig;
use lunar_core::build::levels::{self, Levels};
use lunar_core::build::manifest::{self, CheckOptions, KernelCheck};
use lunar_core::build::not_loaded::{self, ModulesNotLoaded};
use lunar_core::build::pipeline::Fragment;
use lunar_core::build::problem::Problem;
use lunar_core::build::relations;
use lunar_core::build::show;
use lunar_core::build::staged::StagedView;
use lunar_core::build::vendor::{self, VendorInput};
use lunar_core::config::{FeatureMode, FeatureRef, Profile, Project};
use lunar_core::infra::home::Home;
use lunar_core::plugin::hook::BuildHooks;

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

/// The fixture's trust.toml in the project root `dir`: the vendor that the
/// tests read is lunar's, whose URL puts code into the kernel build.
fn trust_lunar(dir: &Path) {
    fs::copy(fixture_project().join("trust.toml"), dir.join("trust.toml")).unwrap();
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn fixture(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("relations")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for id in ["a", "b", "c", "d"] {
        feature(&dir, id, "y", "");
    }
    dir
}

fn feature(dir: &Path, id: &str, enable: &str, relations: &str) {
    let dir = dir.join(id);
    let enable = match enable {
        "y" => "true",
        "n" => "false",
        other => other,
    };
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.toml"), format!(
        "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[relations]\n{relations}\n[preset]\nenable = {enable}\n"
    )).unwrap();
    fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
    fs::write(dir.join("build.toml"), "").unwrap();
}

fn contributor(dir: &Path, id: &str, enable: &str, host: &str) {
    // `relations.requires` gets the host from `contribute.host`.
    feature(dir, id, enable, "");
    fs::write(
        dir.join(id).join("build.toml"),
        format!("contribute = [{{ host = {host:?}, object = {host:?}, sources = [\"part.c\"], when = \"enable\" }}]\n"),
    )
    .unwrap();
    fs::write(
        dir.join(id).join("part.c"),
        "// SPDX-License-Identifier: GPL-2.0\n",
    )
    .unwrap();
}

fn plan(dir: &Path, refs: &[(&str, FeatureMode)]) -> Result<Vec<PlannedFeature>, String> {
    let refs: Vec<_> = refs
        .iter()
        .map(|(id, mode)| FeatureRef {
            name: id.to_string(),
            mode: *mode,
        })
        .collect();
    let project = Project::load(&fixture_project()).unwrap();
    let specs = feature::load_specs(dir, &refs).map_err(|e| e.to_string())?;
    feature::plan(
        &refs,
        &specs,
        project.source("android16-6.12").unwrap(),
        "relations",
    )
    .map_err(|e| e.to_string())
}

fn builtins(dir: &Path, ids: &[&str]) -> Vec<PlannedFeature> {
    plan(
        dir,
        &ids.iter()
            .map(|id| (*id, FeatureMode::Builtin))
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

/// Runs `f` as `--warn W-OFF` does: these fixtures select features and turn
/// them off to test the relations of inactive features, which W-OFF, a lint,
/// would otherwise stop at the plan. `selected_but_off_is_an_error_until_lowered`
/// checks the default.
fn off_lowered<R>(f: impl FnOnce() -> R) -> R {
    let levels = Levels::default()
        .with_cli(&["W-OFF".to_string()], &[])
        .unwrap();
    levels::scoped(levels, f)
}

fn check(dir: &Path, planned: &[PlannedFeature], config: &str) -> Vec<Problem> {
    off_lowered(|| check_at_default_levels(dir, planned, config))
}

fn check_at_default_levels(dir: &Path, planned: &[PlannedFeature], config: &str) -> Vec<Problem> {
    let text = feature::config_fragment(planned, &[])
        .map(|f| f.text)
        .unwrap_or_default()
        + config;
    relations::check(
        &VendorIndex::from_dir(dir).unwrap(),
        planned,
        &kconfig::parse_fragment(&text),
        &replaced_by_builtins(planned),
    )
    .unwrap()
}

/// The modules that the builtin features of `planned` replace, as the
/// module blocklist plugin reports them not loaded.
fn replaced_by_builtins(planned: &[PlannedFeature]) -> ModulesNotLoaded {
    let mut names: Vec<String> = planned
        .iter()
        .filter(|f| f.mode == FeatureMode::Builtin)
        .flat_map(|f| {
            f.spec
                .replaces_modules
                .iter()
                .map(|m| not_loaded::normalize(m))
        })
        .collect();
    names.sort();
    names.dedup();
    ModulesNotLoaded {
        names,
        ..ModulesNotLoaded::default()
    }
}

fn resolve(dir: &Path, profile_body: &str) -> Result<lunar_core::build::ResolvedFeatures, String> {
    let project = Project::load(&fixture_project()).unwrap();
    let mut profile = Profile::parse(&format!(
        "name = \"relations\"\nsource = \"android16-6.12\"\n{profile_body}"
    ))
    .unwrap();
    // The keys of the vendor's plugins (the module blocklist plugin of
    // `blocklist_plugin`).
    let index = VendorIndex::from_dir(dir).unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(&project, &index).unwrap();
    lunar_core::plugin::keys::check_profile_with(&mut profile, &registry)
        .map_err(|error| error.to_string())?;
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.to_path_buf());
    let staged = dir.with_extension("staged");
    off_lowered(|| {
        lunar_core::build::resolve_features(
            &profile,
            project.source(&profile.source).unwrap(),
            &[Fragment {
                name: "profile-inline".to_string(),
                text: profile.config.join("\n"),
                origins: Default::default(),
            }],
            false,
            &mut BuildHooks::of_project(&project, &home),
            &mut || VendorIndex::from_dir(dir),
            &mut |index, names| vendor::stage(&project, &home, &input, index, names, &staged),
        )
    })
    .map(|resolved| resolved.unwrap())
    .map_err(|error| error.to_string())
}

/// The vendor's module blocklist plugin (its fixture) and its feature
/// core/blocklist in the vendor working tree `dir`. Returns whether the
/// sandbox tests run (see [`bwrap_or_skip`]).
fn blocklist_plugin(dir: &Path, test: &str) -> bool {
    feature(dir, "core/blocklist", "y", "");
    // Only the plugin selects it and fills its names option.
    let manifest = dir.join("core/blocklist/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replacen("\n", "\nplugin = \"module-blocklist\"\n", 1),
    )
    .unwrap();
    let path = dir.join("core/blocklist/config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("[names]\ntype = \"string\"\n");
    fs::write(path, text).unwrap();
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    fs::copy(fixture.join("vendor.toml"), dir.join("vendor.toml")).unwrap();
    copy_dir(
        &fixture.join("plugins/module-blocklist"),
        &dir.join("plugins/module-blocklist"),
    );
    bwrap_or_skip(test)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Whether the sandbox tests run: bubblewrap is in PATH. Without it they
/// are skipped only with `LUNAR_TEST_SKIP_SANDBOX=1`.
fn bwrap_or_skip(test: &str) -> bool {
    let found = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file()));
    if found {
        return true;
    }
    if std::env::var("LUNAR_TEST_SKIP_SANDBOX").as_deref() == Ok("1") {
        eprintln!("{test}: skipped: bwrap is not in PATH and LUNAR_TEST_SKIP_SANDBOX=1");
        return false;
    }
    panic!(
        "{test} tests the plugin sandbox and needs bubblewrap (bwrap in PATH); install it, or set \
         LUNAR_TEST_SKIP_SANDBOX=1 to skip the sandbox tests"
    );
}

fn feature_without_preset(
    dir: &Path,
    id: &str,
    kind: &str,
    default: Option<&str>,
    relations: &str,
) {
    feature(dir, id, "y", relations);
    let path = dir.join(id).join("manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("[preset]\nenable = true\n", "")).unwrap();
    if kind == "bool" {
        set_modes(dir, id, "[\"builtin\"]");
    }
    fs::write(dir.join(id).join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(
        dir.join(id).join("config.toml"),
        format!(
            "[enable]\n{}",
            default.map_or_else(String::new, |value| format!("default = {value}\n"))
        ),
    )
    .unwrap();
}

fn errors(problems: &[Problem]) -> Vec<&str> {
    problems
        .iter()
        .filter(|p| p.is_error())
        .map(|p| p.message.as_str())
        .collect()
}

fn ids(planned: &[PlannedFeature]) -> Vec<&str> {
    planned.iter().map(|f| f.spec.name.as_str()).collect()
}

#[test]
fn selected_but_off_warns_and_still_collects_patches() {
    let dir = fixture("off");
    feature(&dir, "a", "n", "requires = [\"b\"]");
    fs::create_dir_all(dir.join("a/patches/android16-6.12")).unwrap();
    fs::write(dir.join("a/patches/android16-6.12/a.patch"), "fixture").unwrap();
    let planned = builtins(&dir, &["a"]);
    let problems = check(&dir, &planned, "");
    assert!(errors(&problems).is_empty(), "{problems:?}");
    assert_eq!(problems.iter().filter(|p| p.code == "W-OFF").count(), 1);
    let project = Project::load(&fixture_project()).unwrap();
    let patches = feature::collect_patches(
        &planned,
        &StagedView::single(&dir, Vec::new()),
        project.source("android16-6.12").unwrap(),
        &[],
        &dir,
    )
    .unwrap();
    assert_eq!(patches.len(), 1);
}

#[test]
fn selected_but_off_is_an_error_until_lowered() {
    let dir = fixture("off-default");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(&dir, "b", "y", "");
    let planned = builtins(&dir, &["a", "b"]);
    let problems = check_at_default_levels(&dir, &planned, "CONFIG_LUNAR_B=n\n");
    // The lint is an error, and the relations are still checked.
    assert_eq!(
        errors(&problems),
        [
            "b is selected but its final enable is n",
            "requires chain a -> b: b is selected but inactive (final enable is n)"
        ]
    );
    let lowered = check(&dir, &planned, "CONFIG_LUNAR_B=n\n");
    let off: Vec<_> = lowered.iter().filter(|p| p.code == "W-OFF").collect();
    assert_eq!(off.len(), 1);
    assert!(!off[0].is_error() && off[0].downgraded, "{off:?}");
}

#[test]
fn requires_rejects_missing_selected_target() {
    let dir = fixture("missing");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    let problems = check(&dir, &builtins(&dir, &["a"]), "");
    assert_eq!(
        errors(&problems),
        ["requires chain a -> b: b is not selected"]
    );
    assert_eq!(problems[0].code, "E-REL");
}

#[test]
fn requires_rejects_selected_but_finally_inactive_target() {
    let dir = fixture("inactive");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    let problems = check(&dir, &builtins(&dir, &["a", "b"]), "CONFIG_LUNAR_B=n\n");
    assert_eq!(
        errors(&problems),
        ["requires chain a -> b: b is selected but inactive (final enable is n)"]
    );
}

#[test]
fn module_requires_stock_for_unselected_or_inactive_target() {
    let dir = fixture("requires-stock");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(
        &dir,
        "b",
        "n",
        "[stock]\nreplaces = [\"stock_b\", \"stock_peer\"]",
    );
    for selected in [false, true] {
        let mut refs = vec![("a", FeatureMode::Module)];
        if selected {
            refs.push(("b", FeatureMode::Module));
        }
        let planned = plan(&dir, &refs).unwrap();
        let problems = check(&dir, &planned, "CONFIG_LUNAR_B=n\n");
        assert!(errors(&problems).is_empty(), "{problems:?}");
        let notes: Vec<_> = problems.iter().filter(|p| p.code == "N-STOCK").collect();
        assert_eq!(notes.len(), 1, "{problems:?}");
        assert_eq!(notes[0].level.as_str(), "note");
        assert_eq!(notes[0].feature.as_deref(), Some("a"));
        assert_eq!(notes[0].file, "a/manifest.toml");
        assert_eq!(
            notes[0].message,
            "a requires b: satisfied by stock module(s) stock_b, stock_peer"
        );
        let v2 = &planned.iter().find(|f| f.spec.name == "a").unwrap().spec.v2;
        assert!(
            !v2.files(true, "")
                .unwrap()
                .iter()
                .any(|(path, _)| path == "Kconfig")
        );
    }
}

#[test]
fn builtin_requires_rejects_stock_for_unselected_or_inactive_target() {
    let dir = fixture("builtin-stock-rejected");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(&dir, "b", "y", "[stock]\nreplaces = [\"stock_b\"]");
    for selected in [false, true] {
        let planned = builtins(&dir, if selected { &["a", "b"] } else { &["a"] });
        let problems = check(&dir, &planned, "CONFIG_LUNAR_B=n\n");
        assert_eq!(errors(&problems).len(), 1, "{problems:?}");
        assert!(problems.iter().any(|p| p.code == "E-REL"));
        assert!(!problems.iter().any(|p| p.code == "N-STOCK"));
    }
}

#[test]
fn corequires_stock_for_builtin_and_module_sources() {
    let dir = fixture("corequires-stock");
    feature(&dir, "a", "y", "corequires = [\"b\"]");
    feature(&dir, "b", "n", "[stock]\nreplaces = [\"stock_b\"]");
    for mode in [FeatureMode::Builtin, FeatureMode::Module] {
        for selected in [false, true] {
            let mut refs = vec![("a", mode)];
            if selected {
                refs.push(("b", FeatureMode::Module));
            }
            let planned = plan(&dir, &refs).unwrap();
            let problems = check(&dir, &planned, "CONFIG_LUNAR_B=n\n");
            assert!(errors(&problems).is_empty(), "{problems:?}");
            let notes: Vec<_> = problems.iter().filter(|p| p.code == "N-STOCK").collect();
            assert_eq!(notes.len(), 1, "{problems:?}");
            assert_eq!(notes[0].level.as_str(), "note");
            assert_eq!(
                notes[0].message,
                "a corequires b: satisfied by stock module(s) stock_b"
            );
            assert!(!planned[0].spec.v2.kconfig().unwrap().contains("LUNAR_B"));
        }
    }
}

#[test]
fn stock_stand_in_stops_transitive_requires_at_inactive_target() {
    let dir = fixture("stock-closure");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(&dir, "b", "y", "requires = [\"c\"]");
    feature(
        &dir,
        "c",
        "n",
        "requires = [\"d\"]\n[stock]\nreplaces = [\"stock_c\"]",
    );
    let planned = plan(
        &dir,
        &[
            ("a", FeatureMode::Module),
            ("b", FeatureMode::Module),
            ("c", FeatureMode::Module),
        ],
    )
    .unwrap();
    let problems = check(&dir, &planned, "");
    assert!(errors(&problems).is_empty(), "{problems:?}");
    assert!(problems.iter().any(|p| p.code == "N-STOCK"
        && p.message == "b requires c: satisfied by stock module(s) stock_c"));
    assert!(
        !problems.iter().any(|p| p.message.contains("-> d")),
        "{problems:?}"
    );
}

#[test]
fn inactive_target_without_replacement_still_rejects_module_relations() {
    let dir = fixture("no-stock");
    for relation in ["requires", "optional", "corequires"] {
        feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
        for selected in [false, true] {
            let mut refs = vec![("a", FeatureMode::Module)];
            if selected {
                refs.push(("b", FeatureMode::Builtin));
            }
            let problems = check(&dir, &plan(&dir, &refs).unwrap(), "CONFIG_LUNAR_B=n\n");
            assert_eq!(errors(&problems).len(), 1, "{problems:?}");
            assert!(problems.iter().any(|p| p.code == "E-REL"));
            assert!(!problems.iter().any(|p| p.code == "N-STOCK"));
        }
    }
}

#[test]
fn active_replacement_targets_keep_requires_mode_and_closure_checks() {
    let dir = fixture("active-stock");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(
        &dir,
        "b",
        "y",
        "requires = [\"c\"]\n[stock]\nreplaces = [\"stock_b\"]",
    );
    for mode in [FeatureMode::Builtin, FeatureMode::Module] {
        let planned = plan(&dir, &[("a", mode), ("b", FeatureMode::Module)]).unwrap();
        let problems = check(&dir, &planned, "");
        if mode == FeatureMode::Builtin {
            assert!(
                errors(&problems)
                    .iter()
                    .any(|p| p.contains("builtin a cannot require module b")),
                "{problems:?}"
            );
        }
        assert!(
            errors(&problems).contains(&"requires chain a -> b -> c: c is not selected"),
            "{problems:?}"
        );
        assert!(!problems.iter().any(|p| p.code == "N-STOCK"));
    }
}

#[test]
fn handwritten_depends_on_corequires_enable_is_not_w_dep() {
    let dir = fixture("corequires-dep");
    feature(&dir, "a", "y", "corequires = [\"b\", \"c\"]");
    let path = dir.join("a/config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("depends = { all = [\"LUNAR_B\"], expr = \"LUNAR_C || SMP\" }\n");
    fs::write(path, text).unwrap();
    let report = manifest::check(
        &VendorIndex::from_dir(&dir).unwrap(),
        None,
        &CheckOptions {
            generate_modinfo: false,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap();
    assert!(
        !report.problems.iter().any(|p| p.code == "W-DEP"),
        "{:?}",
        report.problems
    );
}

#[test]
fn resolver_surfaces_stock_notes_without_selecting_or_staging_target_sources() {
    let project = Project::load(&fixture_project()).unwrap();
    for (relation, mode) in [
        ("requires", "module"),
        ("corequires", "builtin"),
        ("corequires", "module"),
    ] {
        let dir = fixture(&format!("resolved-stock-{relation}-{mode}"));
        feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
        feature(&dir, "b", "y", "[stock]\nreplaces = [\"stock_b\"]");
        let profile: Profile = toml::from_str(&format!(
            "name = \"relations\"\nsource = \"android16-6.12\"\nfeatures = [{{ name = \"a\", mode = \"{mode}\" }}]\n"
        )).unwrap();
        let home = Home::new(dir.join("home"));
        home.ensure().unwrap();
        let input = VendorInput::dir(dir.clone());
        let staged = dir.join("staged");
        let resolved = lunar_core::build::resolve_features(
            &profile,
            project.source(&profile.source).unwrap(),
            &[],
            false,
            &mut BuildHooks::None,
            &mut || VendorIndex::from_dir(&dir),
            &mut |index, names| vendor::stage(&project, &home, &input, index, names, &staged),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ids(&resolved.planned), ["a"]);
        assert!(resolved.not_loaded.is_empty());
        assert!(!staged.join("b/manifest.toml").exists());
        assert_eq!(
            resolved.warnings,
            [format!(
                "N-STOCK note a/manifest.toml a {relation} b: satisfied by stock module(s) stock_b"
            )]
        );
    }
}

#[test]
fn resolver_rejects_stock_modules_blocked_by_profile_or_block_list() {
    for (relation, mode) in [
        ("requires", "module"),
        ("corequires", "builtin"),
        ("corequires", "module"),
    ] {
        for modules in ["block = [\"stock_peer\"]", "block_lists = [\"peers\"]"] {
            let dir = fixture(&format!("blocked-stock-{relation}-{mode}"));
            feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
            feature(
                &dir,
                "b",
                "y",
                "[stock]\nreplaces = [\"stock_b\", \"stock-peer\"]",
            );
            if !blocklist_plugin(
                &dir,
                "resolver_rejects_stock_modules_blocked_by_profile_or_block_list",
            ) {
                return;
            }
            fs::create_dir_all(dir.join("blocklists")).unwrap();
            fs::write(
                dir.join("blocklists/peers.toml"),
                "description = \"Blocked stock peer\"\nmodules = [\"stock_peer\"]\n",
            )
            .unwrap();
            let error = resolve(
                &dir,
                &format!(
                    "features = [{{ name = \"a\", mode = \"{mode}\" }}]\n[modules]\n{modules}\n"
                ),
            )
            .unwrap_err();
            assert!(error.contains("E-REL"), "{error}");
            assert!(
                error.contains(&format!(
                    "a {relation} b: stock module(s) stock-peer are among the modules the build expects not to load"
                )),
                "{error}"
            );
            assert!(!error.contains("N-STOCK"), "{error}");
        }
    }
}

#[test]
fn resolver_rejects_stock_modules_blocked_by_inactive_builtin_target() {
    for (relation, mode) in [
        ("requires", "module"),
        ("corequires", "builtin"),
        ("corequires", "module"),
    ] {
        let dir = fixture(&format!("inactive-blocked-stock-{relation}-{mode}"));
        feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
        feature(&dir, "b", "y", "[stock]\nreplaces = [\"stock_b\"]");
        if !blocklist_plugin(
            &dir,
            "resolver_rejects_stock_modules_blocked_by_inactive_builtin_target",
        ) {
            return;
        }
        let error = resolve(
            &dir,
            &format!(
                "features = [{{ name = \"a\", mode = \"{mode}\" }}, \"b\"]\nconfig = [\"CONFIG_LUNAR_B=n\"]\n"
            ),
        )
        .unwrap_err();
        assert!(error.contains("E-REL"), "{error}");
        assert!(
            error.contains(&format!(
                "a {relation} b: stock module(s) stock_b are among the modules the build expects not to load"
            )),
            "{error}"
        );
        assert!(!error.contains("N-STOCK"), "{error}");
    }
}

#[test]
fn resolver_rejects_conflicts_for_active_builtin_defaults_without_presets() {
    for (kind, default) in [
        ("tristate", "true"),
        ("tristate", "\"m\""),
        ("bool", "true"),
    ] {
        let dir = fixture(&format!("default-conflict-{kind}-{default}"));
        feature_without_preset(&dir, "a", kind, Some(default), "conflicts = [\"b\"]");
        feature_without_preset(&dir, "b", kind, Some(default), "");
        let error = resolve(&dir, "features = [\"a\", \"b\"]\n").unwrap_err();
        assert!(error.contains("E-REL"), "{error}");
        assert!(
            error.contains("a conflicts with b, which is active too"),
            "{error}"
        );
        assert!(!error.contains("W-OFF"), "{error}");
    }
}

#[test]
fn resolver_warns_for_inactive_or_missing_builtin_defaults_without_presets() {
    for (kind, default) in [
        ("tristate", Some("false")),
        ("tristate", None),
        ("bool", Some("false")),
        ("bool", None),
    ] {
        let dir = fixture(&format!("default-off-{kind}-{default:?}"));
        feature_without_preset(&dir, "a", kind, default, "requires = [\"b\"]");
        let resolved = resolve(&dir, "features = [\"a\"]\n").unwrap();
        assert!(feature::config_fragment(&resolved.planned, &[]).is_none());
        assert_eq!(
            resolved.warnings,
            ["W-OFF warning a/manifest.toml a is selected but its final enable is n"]
        );
    }
}

#[test]
fn resolver_rejects_nonliteral_builtin_defaults_without_requests() {
    let dir = fixture("default-expression");
    feature_without_preset(
        &dir,
        "a",
        "tristate",
        Some("[{ value = true, if = { all = [\"SMP\"] } }, { value = false }]"),
        "",
    );
    let error = resolve(&dir, "features = [\"a\"]\n").unwrap_err();
    assert!(error.contains("E-REL"), "{error}");
    assert!(
        error.contains("the relation checker needs a literal default (y/m/n) or an explicit preset/profile request"),
        "{error}"
    );
    assert!(!error.contains("W-OFF"), "{error}");
}

#[test]
fn resolver_uses_explicit_requests_before_builtin_defaults() {
    let dir = fixture("default-explicit-requests");
    for default in [
        "true",
        "[{ value = true, if = { all = [\"SMP\"] } }, { value = false }]",
    ] {
        feature_without_preset(&dir, "a", "tristate", Some(default), "conflicts = [\"b\"]");
        let resolved = resolve(
            &dir,
            "features = [\"a\", \"b\"]\nconfig = [\"CONFIG_LUNAR_A=n\"]\n",
        )
        .unwrap();
        assert_eq!(resolved.warnings.len(), 1, "{resolved:?}");
        assert!(resolved.warnings[0].contains("W-OFF"), "{resolved:?}");
        let path = dir.join("a/manifest.toml");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("[preset]\nenable = false\n");
        fs::write(path, text).unwrap();
        let resolved = resolve(&dir, "features = [\"a\", \"b\"]\n").unwrap();
        assert_eq!(resolved.warnings.len(), 1, "{resolved:?}");
        assert!(resolved.warnings[0].contains("W-OFF"), "{resolved:?}");
    }
}

#[test]
fn resolver_module_activity_uses_make_arguments_despite_kconfig_defaults() {
    let dir = fixture("default-module");
    for default in [
        "true",
        "[{ value = true, if = { all = [\"SMP\"] } }, { value = false }]",
    ] {
        feature_without_preset(&dir, "a", "tristate", Some(default), "requires = [\"b\"]");
        let resolved = resolve(
            &dir,
            "features = [{ name = \"a\", mode = \"module\" }]\nconfig = [\"CONFIG_LUNAR_A=y\"]\n",
        )
        .unwrap();
        assert_eq!(resolved.warnings.len(), 1, "{resolved:?}");
        assert!(resolved.warnings[0].contains("W-OFF"), "{resolved:?}");
    }
}

#[test]
fn final_enable_and_assertions_share_last_request_wins() {
    let dir = fixture("last-request");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(&dir, "b", "n", "");
    let planned = builtins(&dir, &["a", "b"]);
    let overrides = "# CONFIG_LUNAR_B is not set\nCONFIG_LUNAR_B=y\n";
    assert!(check(&dir, &planned, overrides).is_empty());
    let fragment = feature::config_fragment(&planned, &[]).unwrap().text + overrides;
    let requests = kconfig::parse_fragment(&fragment);
    assert!(
        kconfig::assert_requested(&requests, "CONFIG_LUNAR_A=y\nCONFIG_LUNAR_B=y\n")
            .iter()
            .all(|a| a.ok)
    );
    assert_eq!(
        check(&dir, &planned, "# CONFIG_LUNAR_B is not set\n")
            .iter()
            .filter(|p| p.code == "W-OFF")
            .count(),
        1
    );
}

#[test]
fn conflicts_require_both_features_to_be_active_and_are_symmetric() {
    let dir = fixture("conflicts");
    feature(&dir, "a", "y", "conflicts = [\"b\"]");
    for order in [["a", "b"], ["b", "a"]] {
        let planned = builtins(&dir, &order);
        assert_eq!(errors(&check(&dir, &planned, "")).len(), 1);
        for off in ["CONFIG_LUNAR_A=n\n", "CONFIG_LUNAR_B=n\n"] {
            assert!(errors(&check(&dir, &planned, off)).is_empty());
        }
    }
}

#[test]
fn builtin_requires_module_is_rejected_but_other_modes_are_allowed() {
    let dir = fixture("modes");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    for source in [FeatureMode::Builtin, FeatureMode::Module] {
        for target in [FeatureMode::Builtin, FeatureMode::Module] {
            let planned = plan(&dir, &[("a", source), ("b", target)]).unwrap();
            let problems = check(&dir, &planned, "");
            assert_eq!(
                errors(&problems).len(),
                usize::from(source == FeatureMode::Builtin && target == FeatureMode::Module),
                "{problems:?}"
            );
            if !errors(&problems).is_empty() {
                assert!(errors(&problems)[0].contains("builtin a cannot require module b"));
            }
        }
    }
}

#[test]
fn modules_use_make_arguments_even_when_kernel_config_disables_the_symbol() {
    let dir = fixture("module-enable");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Module), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert!(check(&dir, &planned, "CONFIG_LUNAR_B=n\n").is_empty());
    feature(&dir, "b", "n", "");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Module), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert_eq!(
        errors(&check(&dir, &planned, "CONFIG_LUNAR_B=y\n")).len(),
        1
    );
}

#[test]
fn transitive_requires_reports_the_full_missing_chain() {
    let dir = fixture("closure");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    feature(&dir, "b", "y", "requires = [\"c\"]");
    let problems = check(&dir, &builtins(&dir, &["a", "b"]), "");
    assert!(
        errors(&problems).contains(&"requires chain a -> b -> c: c is not selected"),
        "{problems:?}"
    );
    assert!(check(&dir, &builtins(&dir, &["a", "b", "c"]), "").is_empty());
}

#[test]
fn requires_cycles_are_rejected_even_when_presets_are_off() {
    let dir = fixture("requires-cycle");
    feature(&dir, "a", "n", "requires = [\"b\"]");
    feature(&dir, "b", "n", "requires = [\"a\"]");
    let error = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Builtin)],
    )
    .unwrap_err();
    assert!(
        error.contains("E-REL") && error.contains("a -> b -> a"),
        "{error}"
    );
}

#[test]
fn requires_adds_enable_kconfig_dependencies_and_deduplicates_handwritten_ones() {
    let dir = fixture("kconfig");
    feature(&dir, "a", "y", "requires = [\"b\", \"c\", \"b\"]");
    let path = dir.join("a/config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("depends = { all = [\"SMP\", \"LUNAR_B\"] }\n");
    fs::write(path, text).unwrap();
    let spec = feature::load_v2(
        &dir.join("a"),
        "a",
        false,
        lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
        &Default::default(),
    )
    .unwrap();
    let v2 = spec.v2;
    let text = v2.kconfig().unwrap();
    assert!(
        text.contains("depends on SMP && LUNAR_B && LUNAR_C\n"),
        "{text}"
    );
    assert_eq!(text.matches("LUNAR_B").count(), 1);
    assert!(
        !v2.files(true, "")
            .unwrap()
            .iter()
            .any(|(name, _)| name == "Kconfig")
    );
}

#[test]
fn raw_conjunct_dependencies_are_deduplicated_but_alternatives_are_not() {
    let dir = fixture("kconfig-expr");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    for (expression, count) in [("(LUNAR_B)", 1), ("LUNAR_B || SMP", 2)] {
        fs::write(
            dir.join("a/config.toml"),
            format!("[enable]\ndepends = {{ expr = \"{expression}\" }}\n"),
        )
        .unwrap();
        let spec = feature::load_v2(
            &dir.join("a"),
            "a",
            false,
            lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(spec.v2.kconfig().unwrap().matches("LUNAR_B").count(), count);
    }
}

#[test]
fn handwritten_feature_depends_without_requires_warns_with_owner() {
    let dir = fixture("dep-warning");
    let path = dir.join("a/config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("depends = { all = [\"LUNAR_B\"], expr = \"LUNAR_C || SMP\" }\n");
    fs::write(&path, &text).unwrap();
    let options = CheckOptions {
        generate_modinfo: false,
        kernel: KernelCheck::Skip,
        repo_wide: false,
        today: lunar_core::source::version::Date::today_utc(),
        review_after: None,
    };
    let index = VendorIndex::from_dir(&dir).unwrap();
    let report = manifest::check(&index, None, &options).unwrap();
    let warnings: Vec<_> = report
        .problems
        .iter()
        .filter(|p| p.code == "W-DEP")
        .collect();
    assert_eq!(warnings.len(), 2, "{:?}", report.problems);
    assert!(
        warnings
            .iter()
            .any(|p| p.message.contains("enable symbol of b"))
    );
    assert!(
        warnings
            .iter()
            .all(|p| p.file == "a/config.toml" && p.line.is_some())
    );
    feature(&dir, "a", "y", "requires = [\"b\", \"c\"]");
    fs::write(path, text).unwrap();
    let report = manifest::check(&VendorIndex::from_dir(&dir).unwrap(), None, &options).unwrap();
    assert!(!report.problems.iter().any(|p| p.code == "W-DEP"));
}

#[test]
fn corequires_checks_missing_and_inactive_peers() {
    let dir = fixture("corequires");
    feature(&dir, "a", "y", "corequires = [\"b\"]");
    assert!(
        errors(&check(&dir, &builtins(&dir, &["a"]), ""))[0]
            .contains("corequires b, which is not selected")
    );
    assert!(
        errors(&check(
            &dir,
            &builtins(&dir, &["a", "b"]),
            "CONFIG_LUNAR_B=n\n"
        ))[0]
            .contains("inactive")
    );
    assert!(errors(&check(&dir, &builtins(&dir, &["a"]), "CONFIG_LUNAR_A=n\n")).is_empty());
}

#[test]
fn corequires_cycles_allow_mixed_modes_without_order_or_kconfig_edges() {
    let dir = fixture("corequires-cycle");
    feature(&dir, "a", "y", "corequires = [\"b\"]");
    feature(&dir, "b", "y", "corequires = [\"a\"]");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert_eq!(ids(&planned), ["a", "b"]);
    assert!(check(&dir, &planned, "").is_empty());
    assert!(!planned[0].spec.v2.kconfig().unwrap().contains("depends on"));
}

#[test]
fn after_orders_patches_and_modules_without_membership_activity_or_mode_checks() {
    let dir = fixture("after");
    feature(&dir, "a", "y", "after = [\"b\", \"absent\"]");
    assert!(check(&dir, &builtins(&dir, &["a"]), "").is_empty());
    feature(&dir, "b", "n", "");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert_eq!(ids(&planned), ["b", "a"]);
    assert!(errors(&check(&dir, &planned, "")).is_empty());
    assert!(!planned[1].spec.v2.kconfig().unwrap().contains("depends on"));
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Module), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert_eq!(
        feature::module_features(&planned)
            .iter()
            .map(|f| f.spec.name.as_str())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );
    for id in ["a", "b"] {
        let patches = dir.join(id).join("patches/android16-6.12");
        fs::create_dir_all(&patches).unwrap();
        fs::write(patches.join("test.patch"), "fixture").unwrap();
    }
    let planned = builtins(&dir, &["a", "b"]);
    let project = Project::load(&fixture_project()).unwrap();
    let patches = feature::collect_patches(
        &planned,
        &StagedView::single(&dir, Vec::new()),
        project.source("android16-6.12").unwrap(),
        &[],
        &dir,
    )
    .unwrap();
    assert_eq!(
        patches.iter().map(|p| p.path.clone()).collect::<Vec<_>>(),
        [
            dir.join("b/patches/android16-6.12/test.patch"),
            dir.join("a/patches/android16-6.12/test.patch")
        ]
    );
}

#[test]
fn after_cycles_and_contradictions_with_requires_are_rejected() {
    let dir = fixture("after-cycle");
    for relation in ["after", "requires"] {
        feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
        feature(&dir, "b", "y", "after = [\"a\"]");
        let error = plan(
            &dir,
            &[("a", FeatureMode::Builtin), ("b", FeatureMode::Module)],
        )
        .unwrap_err();
        assert!(
            error.contains("E-REL") && error.contains("a -> b -> a"),
            "{error}"
        );
    }
}

#[test]
fn topological_order_preserves_every_already_valid_order_and_earliest_ready_feature() {
    let dir = fixture("stable-order");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    for order in [
        ["c", "b", "d", "a"],
        ["b", "a", "c", "d"],
        ["b", "c", "a", "d"],
    ] {
        assert_eq!(ids(&builtins(&dir, &order)), order);
    }
    assert_eq!(
        ids(&builtins(&dir, &["a", "c", "b", "d"])),
        ["c", "b", "a", "d"]
    );
}

#[test]
fn resolved_show_uses_device_overrides_fragment_files_and_final_inline_requests() {
    let dir = fixture("resolved-requests");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    let mut project = Project::load(&fixture_project()).unwrap();
    project.root = dir.clone();
    trust_lunar(&dir);
    project.devices = Default::default();
    project
        .devices
        .socs
        .insert("test".into(), toml::from_str("").unwrap());
    project
        .devices
        .oems
        .insert("test".into(), toml::from_str("").unwrap());
    project.devices.devices.insert(
        "test".into(),
        toml::from_str(
            "soc = \"test\"\noem = \"test\"\n[kernel.\"android16-6.12\"]\nstatus = \"supported\"\nfeatures = [\"a\", \"b\"]\ndefconfig = { LUNAR_B = \"n\" }\n",
        ).unwrap(),
    );
    let profile: Profile =
        toml::from_str("name = \"relations\"\nsource = \"android16-6.12\"\ndevice = \"test\"\n")
            .unwrap();
    project.profiles.insert(profile.name.clone(), profile);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());
    let error = show::resolve(&project, &home, "relations", &input).unwrap_err();
    assert!(
        error.to_string().contains("selected but inactive"),
        "{error}"
    );
    fs::write(dir.join("on.config"), "CONFIG_LUNAR_B=y\n").unwrap();
    project.profiles.get_mut("relations").unwrap().config = vec!["on.config".into()].into();
    let shown = show::resolve(&project, &home, "relations", &input).unwrap();
    let requests = kconfig::parse_fragment(
        &shown
            .config
            .iter()
            .map(|l| format!("{}\n", l.line))
            .collect::<String>(),
    );
    // The fragment file is written in the deprecated config array.
    assert!(
        shown
            .warnings
            .iter()
            .all(|w| w.starts_with("config.deprecated: ")),
        "{:?}",
        shown.warnings
    );
    assert!(
        kconfig::assert_requested(&requests, "CONFIG_LUNAR_A=y\nCONFIG_LUNAR_B=y\n")
            .iter()
            .all(|a| a.ok)
    );
    project
        .profiles
        .get_mut("relations")
        .unwrap()
        .config
        .push("CONFIG_LUNAR_B=n".into());
    let error = show::resolve(&project, &home, "relations", &input).unwrap_err();
    assert!(
        error.to_string().contains("selected but inactive"),
        "{error}"
    );
}

#[test]
fn inactive_source_keeps_unselected_target_kconfig_metadata_without_selecting_it() {
    let dir = fixture("unselected-metadata");
    feature(&dir, "a", "n", "requires = [\"b\"]");
    let project = Project::load(&fixture_project()).unwrap();
    let profile: Profile =
        toml::from_str("name = \"relations\"\nsource = \"android16-6.12\"\nfeatures = [\"a\"]\n")
            .unwrap();
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());
    let staged = dir.join("staged");
    let resolved = off_lowered(|| {
        lunar_core::build::resolve_features(
            &profile,
            project.source(&profile.source).unwrap(),
            &[],
            false,
            &mut BuildHooks::None,
            &mut || VendorIndex::from_dir(&dir),
            &mut |index, names| vendor::stage(&project, &home, &input, index, names, &staged),
        )
    })
    .unwrap()
    .unwrap();
    assert_eq!(ids(&resolved.planned), ["a"]);
    assert!(
        resolved.planned[0]
            .spec
            .v2
            .kconfig()
            .unwrap()
            .contains("depends on LUNAR_B\n")
    );
    assert!(resolved.view.join("b/config.toml").is_file());
    assert!(staged.join("lunar/b/config.toml").is_file());
    assert!(!resolved.view.join("b/manifest.toml").exists());
    assert!(resolved.warnings.iter().any(|w| w.contains("W-OFF")));
}

#[test]
fn features_without_enable_options_keep_membership_and_skip_generated_depends() {
    let dir = fixture("without-enable");
    feature(&dir, "a", "y", "requires = [\"b\"]");
    for id in ["a", "b"] {
        let path = dir.join(id).join("manifest.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)
                .unwrap()
                .replace("enable = true", ""),
        )
        .unwrap();
        fs::write(dir.join(id).join("config.toml"), "").unwrap();
    }
    assert_eq!(errors(&check(&dir, &builtins(&dir, &["a"]), "")).len(), 1);
    let planned = builtins(&dir, &["a", "b"]);
    assert!(check(&dir, &planned, "").is_empty());
    assert!(!planned[1].spec.v2.kconfig().unwrap().contains("depends on"));
}

#[test]
fn repository_checks_requires_cycles_and_new_relation_ids_but_after_needs_no_member() {
    let dir = fixture("relation-definitions");
    let check = || {
        manifest::check(
            &VendorIndex::from_dir(&dir).unwrap(),
            None,
            &CheckOptions {
                generate_modinfo: false,
                kernel: KernelCheck::Skip,
                repo_wide: false,
                today: lunar_core::source::version::Date::today_utc(),
                review_after: None,
            },
        )
        .unwrap()
    };
    feature(&dir, "a", "n", "requires = [\"b\"]");
    feature(&dir, "b", "n", "requires = [\"a\"]");
    assert!(
        check()
            .problems
            .iter()
            .any(|p| p.code == "E-REL" && p.message.contains("a -> b -> a"))
    );
    feature(&dir, "a", "y", "after = [\"absent\"]");
    feature(&dir, "b", "y", "");
    assert!(!check().problems.iter().any(|p| p.code == "E-REL"));
    for relation in ["corequires", "after"] {
        feature(
            &dir,
            "a",
            "y",
            &format!("{relation} = [\"../outside\", \"a\"]"),
        );
        let problems = check().problems;
        assert_eq!(problems.iter().filter(|p| p.code == "E-REL").count(), 2);
    }
}

#[test]
fn optional_uses_stock_rules_for_each_source_form() {
    let dir = fixture("optional-absent");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    feature(&dir, "b", "n", "[stock]\nreplaces = [\"stock_b\"]");
    for mode in [FeatureMode::Builtin, FeatureMode::Module] {
        for selected in [false, true] {
            let mut refs = vec![("a", mode)];
            if selected {
                refs.push(("b", FeatureMode::Module));
            }
            let problems = check(&dir, &plan(&dir, &refs).unwrap(), "");
            assert!(errors(&problems).is_empty(), "{problems:?}");
            let notes: Vec<_> = problems.iter().filter(|p| p.code == "N-STOCK").collect();
            if mode == FeatureMode::Module {
                assert_eq!(notes.len(), 1);
                assert_eq!(
                    notes[0].message,
                    "a optional b: satisfied by stock module(s) stock_b"
                );
            } else {
                assert!(notes.is_empty(), "{notes:?}");
            }
        }
    }
    feature(&dir, "a", "n", "optional = [\"b\"]");
    feature(&dir, "b", "y", "");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Module)],
    )
    .unwrap();
    assert!(errors(&check(&dir, &planned, "")).is_empty());
}

#[test]
fn optional_rejects_active_module_provider_for_builtin_consumer() {
    let dir = fixture("optional-mode");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    let planned = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Module)],
    )
    .unwrap();
    let problems = check(&dir, &planned, "");
    assert_eq!(
        errors(&problems),
        ["a optional b: builtin a cannot require module b"]
    );
    assert_eq!(problems[0].code, "E-REL");
    for (source, target) in [
        (FeatureMode::Builtin, FeatureMode::Builtin),
        (FeatureMode::Module, FeatureMode::Builtin),
        (FeatureMode::Module, FeatureMode::Module),
    ] {
        let planned = plan(&dir, &[("a", source), ("b", target)]).unwrap();
        assert!(errors(&check(&dir, &planned, "")).is_empty());
    }
}

#[test]
fn optional_orders_selected_providers_and_rejects_ordering_cycles() {
    let dir = fixture("optional-order");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    assert_eq!(ids(&builtins(&dir, &["a", "b", "c"])), ["b", "a", "c"]);
    feature(&dir, "b", "y", "after = [\"a\"]");
    let error = plan(
        &dir,
        &[("a", FeatureMode::Builtin), ("b", FeatureMode::Builtin)],
    )
    .unwrap_err();
    assert!(
        error.contains("E-REL") && error.contains("a -> b -> a"),
        "{error}"
    );
}

#[test]
fn optional_adds_kconfig_mode_guards_without_selecting_provider_sources() {
    let dir = fixture("optional-kconfig");
    feature(&dir, "a", "y", "optional = [\"b\", \"b\", \"c\"]");
    let resolved = resolve(&dir, "features = [\"a\"]\n").unwrap();
    assert_eq!(ids(&resolved.planned), ["a"]);
    assert!(
        !dir.with_extension("staged")
            .join("b/manifest.toml")
            .exists()
    );
    let text = resolved.planned[0].spec.v2.kconfig().unwrap();
    for symbol in ["LUNAR_B", "LUNAR_C"] {
        let guard = format!("{symbol} || !{symbol}");
        assert_eq!(text.matches(&guard).count(), 1, "{text}");
        assert!(!text.contains(&format!("depends on {symbol}\n")), "{text}");
    }
}

#[test]
fn optional_deduplicates_conjunctive_guards_but_not_disjunctive_mentions() {
    let dir = fixture("optional-kconfig-dedup");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    for (expression, count) in [
        ("(LUNAR_B || !LUNAR_B)", 1),
        ("((LUNAR_B || !LUNAR_B) && SMP)", 1),
        ("(LUNAR_B || !LUNAR_B) && SMP || MODULES", 2),
    ] {
        fs::write(
            dir.join("a/config.toml"),
            format!("[enable]\ndepends = {{ expr = \"{expression}\" }}\n"),
        )
        .unwrap();
        let planned = builtins(&dir, &["a"]);
        let mut v2 = planned[0].spec.v2.as_ref().clone();
        v2.add_optional_depends(&["LUNAR_B".to_string()]);
        let text = v2.kconfig().unwrap();
        assert_eq!(text.matches("LUNAR_B || !LUNAR_B").count(), count, "{text}");
    }
}

#[test]
fn optional_handwritten_depends_is_not_w_dep_and_targets_are_validated() {
    let dir = fixture("optional-definitions");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    fs::write(
        dir.join("a/config.toml"),
        "[enable]\ndepends = { expr = \"LUNAR_B || !LUNAR_B\" }\n",
    )
    .unwrap();
    let check = || {
        manifest::check(
            &VendorIndex::from_dir(&dir).unwrap(),
            None,
            &CheckOptions {
                generate_modinfo: false,
                kernel: KernelCheck::Skip,
                repo_wide: false,
                today: lunar_core::source::version::Date::today_utc(),
                review_after: None,
            },
        )
        .unwrap()
    };
    assert!(!check().problems.iter().any(|p| p.code == "W-DEP"));
    feature(&dir, "a", "y", "optional = [\"absent\"]");
    assert!(
        check()
            .problems
            .iter()
            .any(|p| p.code == "E-REL" && p.message.contains("relations.optional entry absent"))
    );
    feature(&dir, "a", "y", "optional = [\"../outside\", \"a\"]");
    assert_eq!(
        check()
            .problems
            .iter()
            .filter(|p| p.code == "E-REL")
            .count(),
        2
    );
}

#[test]
fn walt_builtin_without_xiaomi_providers_resolves() {
    let dir = fixture("walt-no-xiaomi");
    let walt = "sched/walt";
    let providers = ["plat_common", "perf_actuator", "rtg", "vip_sched"];
    // Not under oems/: a generic feature never names an OEM feature (E-OEM-LEAK).
    let provider_ids: Vec<_> = providers
        .iter()
        .map(|name| format!("sched/{name}"))
        .collect();
    for (id, module) in provider_ids.iter().zip(providers) {
        feature(
            &dir,
            id,
            "y",
            &format!("[stock]\nreplaces = [\"{module}\"]"),
        );
    }
    feature(&dir, walt, "y", &format!("optional = {provider_ids:?}"));
    if !blocklist_plugin(&dir, "walt_builtin_without_xiaomi_providers_resolves") {
        return;
    }
    let resolved = resolve(&dir, &format!("features = [\"{walt}\"]\n")).unwrap();
    assert_eq!(ids(&resolved.planned), [walt]);
    assert!(resolved.warnings.is_empty());
    assert!(resolved.not_loaded.is_empty());
}

fn layer_project() -> Project {
    let mut project = Project::load(&fixture_project()).unwrap();
    let soc = project.devices.socs.get_mut("qcom/canoe").unwrap();
    soc.keys = Default::default();
    soc.kernel.clear();
    let oem = project.devices.oems.get_mut("xiaomi").unwrap();
    oem.keys = Default::default();
    oem.kernel
        .get_mut("android16-6.12")
        .unwrap()
        .relations
        .clear();
    let device = project.devices.devices.get_mut("popsicle").unwrap();
    device.kernel.get_mut("android16-6.12").unwrap().features = Default::default();
    project
}

fn set_layer_relation(project: &mut Project, layer: &str, id: &str, body: &str) {
    let relations = match layer {
        "oem" => {
            &mut project
                .devices
                .oems
                .get_mut("xiaomi")
                .unwrap()
                .kernel
                .get_mut("android16-6.12")
                .unwrap()
                .relations
        }
        "os" => {
            &mut project
                .devices
                .oems
                .get_mut("xiaomi")
                .unwrap()
                .os
                .get_mut("hyperos4")
                .unwrap()
                .kernel
                .entry("android16-6.12".to_string())
                .or_default()
                .relations
        }
        _ => unreachable!(),
    };
    relations.insert(id.to_string(), toml::from_str(body).unwrap());
}

fn layer_plan(
    project: &mut Project,
    dir: &Path,
    body: &str,
) -> Result<show::ResolvedProfile, String> {
    let profile = Profile::parse(&format!(
        "name = \"layer-relations\"\nsource = \"android16-6.12\"\ndevice = \"popsicle\"\nstock = \"OS4.0.0.44.XPBCNXM\"\n{body}"
    ))
    .unwrap();
    project.profiles.insert(profile.name.clone(), profile);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    off_lowered(|| {
        show::resolve(
            project,
            &home,
            "layer-relations",
            &VendorInput::dir(dir.to_path_buf()),
        )
    })
    .map_err(|error| error.to_string())
}

#[test]
fn popsicle_walt_extension_requires_the_xiaomi_stack() {
    let dir = fixture("popsicle-layer-walt");
    let mut project = Project::load(&fixture_project()).unwrap();
    for id in &project.devices.devices["popsicle"].kernel["android16-6.12"].features {
        feature(&dir, &id.name, "y", "");
    }
    fs::create_dir_all(dir.join("blocklists")).unwrap();
    fs::write(
        dir.join("blocklists/qcom-debug.toml"),
        "description = \"device list\"\nmodules = [\"rdbg\"]\n",
    )
    .unwrap();
    if !blocklist_plugin(&dir, "popsicle_walt_extension_requires_the_xiaomi_stack") {
        return;
    }
    let walt = "sched/walt";
    let extension = "oems/xiaomi/sched/walt_tune";
    let targets: Vec<_> = ["plat_base", "perf_actuator", "group_boost", "prio_boost"]
        .map(|name| format!("oems/xiaomi/sched/{name}"))
        .into();
    for id in &targets {
        feature(&dir, id, "y", "");
    }
    feature(&dir, walt, "y", "");
    feature(&dir, extension, "y", &format!("requires = [\"{walt}\"]"));
    layer_plan(&mut project, &dir, &format!("features = [\"{walt}\"]\n")).unwrap();
    let error = layer_plan(
        &mut project,
        &dir,
        &format!("features = [\"{walt}\", \"{extension}\"]\n"),
    )
    .unwrap_err();
    for target in &targets {
        assert!(
            error.contains(&format!("requires chain {extension} -> {target}")),
            "{error}"
        );
    }
    assert!(
        error.contains("E-REL error boards/oem/xiaomi/oem.toml"),
        "{error}"
    );
    let selection = format!(
        "features = [\"{walt}\", \"{extension}\", {}]\n",
        targets
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let full = layer_plan(&mut project, &dir, &selection).unwrap();
    let rule = &full.relations[0];
    assert_eq!(rule.feature, extension);
    assert_eq!(rule.relations.requires, targets);
    assert_eq!(rule.origin.file, "boards/oem/xiaomi/oem.toml");
    let device = project
        .devices
        .show_resolved("popsicle", "android16-6.12")
        .unwrap()
        .0;
    assert_eq!(
        device.resolved.relations[0].origin.file,
        "boards/oem/xiaomi/oem.toml"
    );
}

#[test]
fn layer_requires_checks_membership_activation_and_modes() {
    let dir = fixture("layer-requires-membership");
    for (layer, file) in [
        ("oem", "boards/oem/xiaomi/oem.toml"),
        ("os", "boards/oem/xiaomi/os/hyperos4.toml"),
    ] {
        let mut project = layer_project();
        set_layer_relation(&mut project, layer, "a", "requires = [\"b\"]");
        for (body, reason) in [
            ("features = [\"a\"]\n", "b is not selected"),
            (
                "features = [\"a\", \"b\"]\nconfig = [\"CONFIG_LUNAR_B=n\"]\n",
                "b is selected but inactive",
            ),
            (
                "features = [\"a\", { name = \"b\", mode = \"module\" }]\n",
                "builtin a cannot require module b",
            ),
        ] {
            let error = layer_plan(&mut project, &dir, body).unwrap_err();
            assert!(
                error.contains("E-REL") && error.contains(file) && error.contains(reason),
                "{error}"
            );
        }
        assert!(layer_plan(&mut project, &dir, "features = [\"a\", \"b\"]\n").is_ok());
        assert!(
            layer_plan(
                &mut project,
                &dir,
                "features = [\"a\"]\nconfig = [\"CONFIG_LUNAR_A=n\"]\n"
            )
            .is_ok()
        );
        assert!(layer_plan(&mut project, &dir, "features = [\"b\"]\n").is_ok());
    }
}

#[test]
fn layer_requires_checks_transitive_closure_with_layer_provenance() {
    let dir = fixture("layer-requires-closure");
    for layer_first in [false, true] {
        let mut project = layer_project();
        feature(
            &dir,
            "a",
            "y",
            if layer_first {
                ""
            } else {
                "requires = [\"b\"]"
            },
        );
        feature(
            &dir,
            "b",
            "y",
            if layer_first {
                "requires = [\"c\"]"
            } else {
                ""
            },
        );
        set_layer_relation(
            &mut project,
            "os",
            if layer_first { "a" } else { "b" },
            if layer_first {
                "requires = [\"b\"]"
            } else {
                "requires = [\"c\"]"
            },
        );
        let error = layer_plan(&mut project, &dir, "features = [\"a\", \"b\"]\n").unwrap_err();
        assert!(
            error.contains("boards/oem/xiaomi/os/hyperos4.toml requires chain a -> b -> c"),
            "{error}"
        );
    }
    for relation in ["requires", "optional"] {
        let mut project = layer_project();
        feature(&dir, "a", "y", &format!("{relation} = [\"b\"]"));
        feature(&dir, "b", "y", "requires = [\"c\"]");
        set_layer_relation(&mut project, "os", "a", "requires = [\"b\"]");
        let error = layer_plan(
            &mut project,
            &dir,
            "features = [{ name = \"a\", mode = \"module\" }, \"b\"]\n",
        )
        .unwrap_err();
        assert!(
            error.contains("boards/oem/xiaomi/os/hyperos4.toml requires chain a -> b -> c"),
            "{error}"
        );
    }
}

#[test]
fn layer_requires_orders_only_active_sources_and_leaves_kconfig_unchanged() {
    let dir = fixture("layer-requires-order");
    for layer in ["oem", "os"] {
        let mut project = layer_project();
        set_layer_relation(&mut project, layer, "a", "requires = [\"b\"]");
        let shown = layer_plan(&mut project, &dir, "features = [\"a\", \"b\"]\n").unwrap();
        assert_eq!(
            shown
                .features
                .iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
        let off = layer_plan(
            &mut project,
            &dir,
            "features = [\"a\", \"b\"]\nconfig = [\"CONFIG_LUNAR_A=n\"]\n",
        )
        .unwrap();
        assert_eq!(
            off.features
                .iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        let home = Home::new(dir.join("home"));
        let (profile, _, _) =
            lunar_core::build::build_profile(&project, "layer-relations", &mut || {
                VendorIndex::from_dir(&dir)
            })
            .unwrap();
        let staged = dir.join("kconfig-staged");
        let resolved = lunar_core::build::resolve_features(
            &profile,
            project.source(&profile.source).unwrap(),
            &[],
            false,
            &mut BuildHooks::None,
            &mut || VendorIndex::from_dir(&dir),
            &mut |index, names| {
                vendor::stage(
                    &project,
                    &home,
                    &VendorInput::dir(dir.clone()),
                    index,
                    names,
                    &staged,
                )
            },
        )
        .unwrap()
        .unwrap();
        let a = resolved
            .planned
            .iter()
            .find(|f| f.spec.name == "a")
            .unwrap();
        let kconfig = a.spec.v2.kconfig().unwrap();
        assert!(!kconfig.contains("LUNAR_B"), "{kconfig}");
    }
}

#[test]
fn layer_requires_cycles_name_every_contributing_layer() {
    let dir = fixture("layer-requires-cycle");
    let mut project = layer_project();
    set_layer_relation(&mut project, "oem", "a", "requires = [\"b\"]");
    set_layer_relation(&mut project, "os", "b", "requires = [\"a\"]");
    let error = layer_plan(&mut project, &dir, "features = [\"a\", \"b\"]\n").unwrap_err();
    for token in [
        "E-REL",
        "a -> b -> a",
        "boards/oem/xiaomi/oem.toml",
        "boards/oem/xiaomi/os/hyperos4.toml",
    ] {
        assert!(error.contains(token), "{error}");
    }
    set_layer_relation(&mut project, "os", "b", "");
    feature(&dir, "b", "y", "after = [\"a\"]");
    let error = layer_plan(&mut project, &dir, "features = [\"a\", \"b\"]\n").unwrap_err();
    assert!(
        error.contains("boards/oem/xiaomi/oem.toml") && error.contains("a -> b -> a"),
        "{error}"
    );
    assert!(
        layer_plan(
            &mut project,
            &dir,
            "features = [\"a\", \"b\"]\nconfig = [\"CONFIG_LUNAR_A=n\"]\n"
        )
        .is_ok()
    );
}

#[test]
fn layer_module_requires_checks_stock_blocklists_and_active_target_closure() {
    let dir = fixture("layer-module-stock");
    let mut project = layer_project();
    set_layer_relation(&mut project, "os", "a", "requires = [\"b\"]");
    feature(
        &dir,
        "b",
        "y",
        "requires = [\"c\"]\n[stock]\nreplaces = [\"stock-b\"]",
    );
    if !blocklist_plugin(
        &dir,
        "layer_module_requires_checks_stock_blocklists_and_active_target_closure",
    ) {
        return;
    }
    let selection = "features = [{ name = \"a\", mode = \"module\" }]\n";
    let stock = layer_plan(&mut project, &dir, selection).unwrap();
    assert_eq!(
        stock.warnings,
        [
            "N-STOCK note boards/oem/xiaomi/os/hyperos4.toml a requires b: satisfied by stock module(s) stock-b"
        ]
    );
    assert!(stock.modules_not_loaded.is_empty());
    let builtin = layer_plan(&mut project, &dir, "features = [\"a\"]\n").unwrap_err();
    assert!(
        builtin.contains("boards/oem/xiaomi/os/hyperos4.toml")
            && builtin.contains("b is not selected"),
        "{builtin}"
    );
    let blocked = layer_plan(
        &mut project,
        &dir,
        &format!("{selection}[modules]\nblock = [\"stock_b\"]\n"),
    )
    .unwrap_err();
    assert!(
        blocked.contains("boards/oem/xiaomi/os/hyperos4.toml")
            && blocked.contains("stock-b are among the modules the build expects not to load"),
        "{blocked}"
    );
    let closure = layer_plan(
        &mut project,
        &dir,
        "features = [{ name = \"a\", mode = \"module\" }, \"b\"]\n",
    )
    .unwrap_err();
    assert!(
        closure.contains("boards/oem/xiaomi/os/hyperos4.toml requires chain a -> b -> c"),
        "{closure}"
    );
    let inactive = layer_plan(&mut project, &dir, "features = [{ name = \"a\", mode = \"module\" }, \"b\"]\nconfig = [\"CONFIG_LUNAR_B=n\"]\n").unwrap_err();
    assert!(
        inactive.contains("boards/oem/xiaomi/os/hyperos4.toml")
            && inactive.contains("stock-b are among the modules the build expects not to load"),
        "{inactive}"
    );
    feature(&dir, "b", "y", "");
    let missing_stock = layer_plan(&mut project, &dir, selection).unwrap_err();
    assert!(
        missing_stock.contains("boards/oem/xiaomi/os/hyperos4.toml")
            && missing_stock.contains("b is not selected"),
        "{missing_stock}"
    );
}

#[test]
fn layer_conflicts_checks_active_features_and_preserves_both_layers() {
    let dir = fixture("layer-conflicts");
    let mut project = layer_project();
    set_layer_relation(&mut project, "oem", "a", "conflicts = [\"b\"]");
    set_layer_relation(&mut project, "os", "a", "conflicts = [\"c\"]");
    for (target, file) in [
        ("b", "boards/oem/xiaomi/oem.toml"),
        ("c", "boards/oem/xiaomi/os/hyperos4.toml"),
    ] {
        let selection = format!("features = [\"a\", \"{target}\"]\n");
        let error = layer_plan(&mut project, &dir, &selection).unwrap_err();
        assert!(
            error.contains(file) && error.contains(&format!("a conflicts with {target}")),
            "{error}"
        );
        assert!(
            layer_plan(
                &mut project,
                &dir,
                &format!(
                    "{selection}config = [\"CONFIG_LUNAR_{}=n\"]\n",
                    target.to_ascii_uppercase()
                )
            )
            .is_ok()
        );
        assert!(
            layer_plan(
                &mut project,
                &dir,
                &format!("{selection}config = [\"CONFIG_LUNAR_A=n\"]\n")
            )
            .is_ok()
        );
    }
    assert!(layer_plan(&mut project, &dir, "features = [\"b\", \"c\"]\n").is_ok());
}

#[test]
fn layer_relations_reject_unknown_ids_even_when_no_features_are_selected() {
    let dir = fixture("layer-unknown-ids");
    for (layer, file) in [
        ("oem", "boards/oem/xiaomi/oem.toml"),
        ("os", "boards/oem/xiaomi/os/hyperos4.toml"),
    ] {
        for (id, relation) in [
            ("absent", "requires = [\"b\"]"),
            ("a", "requires = [\"absent\"]"),
            ("a", "conflicts = [\"absent\"]"),
        ] {
            let mut project = layer_project();
            set_layer_relation(&mut project, layer, id, relation);
            let error = layer_plan(&mut project, &dir, "features = []\n").unwrap_err();
            assert!(
                error.contains("E-REL")
                    && error.contains(file)
                    && error.contains("unknown feature ID absent"),
                "{error}"
            );
        }
    }
}

#[test]
fn module_optional_walt_requires_available_stock_or_active_replacements() {
    let dir = fixture("optional-module-stock");
    if !blocklist_plugin(
        &dir,
        "module_optional_walt_requires_available_stock_or_active_replacements",
    ) {
        return;
    }
    let walt = "sched/walt";
    let modules = ["plat_common", "perf_actuator", "rtg", "vip_sched"];
    let targets: Vec<_> = modules.iter().map(|m| format!("sched/{m}")).collect();
    feature(&dir, walt, "y", &format!("optional = {targets:?}"));
    for (id, module) in targets.iter().zip(modules) {
        feature(
            &dir,
            id,
            "y",
            &format!("[stock]\nreplaces = [\"{module}\"]"),
        );
    }
    let selection = format!("features = [{{ name = \"{walt}\", mode = \"module\" }}]\n");
    let stock = resolve(&dir, &selection).unwrap();
    assert_eq!(
        stock
            .warnings
            .iter()
            .filter(|w| w.contains("N-STOCK"))
            .count(),
        4
    );
    assert!(stock.not_loaded.is_empty());
    for (id, module) in targets.iter().zip(modules) {
        assert!(stock.warnings.iter().any(|w| w.contains(&format!(
            "{walt} optional {id}: satisfied by stock module(s) {module}"
        ))));
        let error = resolve(
            &dir,
            &format!(
                "{selection}[modules]\nblock = [\"{}\"]\n",
                module.replace('_', "-")
            ),
        )
        .unwrap_err();
        assert!(
            error.contains("E-REL")
                && error.contains(&format!(
                    "{module} are among the modules the build expects not to load"
                )),
            "{error}"
        );
        let error = resolve(&dir, &format!(
            "features = [{{ name = \"{walt}\", mode = \"module\" }}, \"{id}\"]\nconfig = [\"CONFIG_LUNAR_{}=n\"]\n",
            id.replace('/', "_").to_ascii_uppercase()
        )).unwrap_err();
        assert!(
            error.contains("E-REL")
                && error.contains(&format!(
                    "{module} are among the modules the build expects not to load"
                )),
            "{error}"
        );
    }
    feature(&dir, &targets[0], "y", "requires = [\"c\"]");
    let error = resolve(&dir, &selection).unwrap_err();
    assert!(
        error.contains("optional chain") && error.contains("not selected"),
        "{error}"
    );
    let error = resolve(
        &dir,
        &format!(
            "features = [{{ name = \"{walt}\", mode = \"module\" }}, \"{}\"]\n",
            targets[0]
        ),
    )
    .unwrap_err();
    assert!(
        error.contains("requires chain") && error.contains("-> c"),
        "{error}"
    );
}

#[test]
fn review_optional_inactive_target_must_not_add_ordering_edge() {
    let dir = fixture("review-optional-inactive-order");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    for (preset, config) in [("n", ""), ("y", "config = [\"CONFIG_LUNAR_B=n\"]\n")] {
        feature(&dir, "b", preset, "after = [\"a\"]");
        let resolved = resolve(&dir, &format!("features = [\"a\", \"b\"]\n{config}"));
        assert!(
            resolved.is_ok(),
            "inactive optional target should be ignored: {resolved:?}"
        );
        assert_eq!(ids(&resolved.unwrap().planned), ["a", "b"]);
    }
    let error = resolve(&dir, "features = [\"a\", \"b\"]\n").unwrap_err();
    assert!(error.contains("a -> b -> a"), "{error}");
    feature_without_preset(&dir, "b", "tristate", Some("false"), "after = [\"a\"]");
    assert!(resolve(&dir, "features = [\"a\", \"b\"]\n").is_ok());
}

#[test]
fn optional_order_uses_final_fragment_activity() {
    let dir = fixture("preset-order-settles");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    feature(&dir, "b", "y", "after = [\"c\"]");
    feature(&dir, "c", "y", "");
    let path = dir.join("c/manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{text}LUNAR_B = \"n\"\n")).unwrap();
    let resolved = resolve(&dir, "features = [\"a\", \"b\", \"c\"]\n").unwrap();
    let fragment = feature::config_fragment(&resolved.planned, &[]).unwrap();
    let requests = kconfig::parse_fragment(&fragment.text);
    let last = kconfig::last_requested(&requests);
    assert_eq!(last["CONFIG_LUNAR_B"].value.as_deref(), Some("y"));
    assert_eq!(ids(&resolved.planned), ["c", "b", "a"], "{}", fragment.text);
}

#[test]
fn layer_cycle_uses_final_fragment_activity() {
    let dir = fixture("layer-preset-cycle");
    let mut project = layer_project();
    set_layer_relation(&mut project, "oem", "a", "requires = [\"b\"]");
    feature(&dir, "a", "y", "after = [\"c\"]");
    feature(&dir, "b", "y", "after = [\"a\"]");
    feature(&dir, "c", "y", "");
    let path = dir.join("c/manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{text}LUNAR_A = \"n\"\n")).unwrap();
    let result = layer_plan(&mut project, &dir, "features = [\"a\", \"b\", \"c\"]\n");
    assert!(
        result.is_err(),
        "Final active a requires b, b is after a: {result:?}"
    );
    let error = result.unwrap_err();
    assert!(
        error.contains("cycle") && error.contains("boards/oem/xiaomi/oem.toml"),
        "{error}"
    );
}

/// Writes a root `vendor.toml` whose members (each requiring the root) are
/// `lunar-<last segment>` in the given namespaces.
fn member_vendors(dir: &Path, namespaces: &[&str]) {
    let manifest = |id: &str, namespace: &str, extra: &str| {
        format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
        )
    };
    fs::write(
        dir.join("vendor.toml"),
        manifest("lunar", "", &format!("members = {namespaces:?}\n")),
    )
    .unwrap();
    for namespace in namespaces {
        let id = format!("lunar-{}", namespace.rsplit('/').next().unwrap());
        fs::create_dir_all(dir.join(namespace)).unwrap();
        fs::write(
            dir.join(namespace).join("vendor.toml"),
            manifest(&id, namespace, "requires = [\"lunar\"]\n"),
        )
        .unwrap();
    }
}

#[test]
fn every_contributor_selects_the_oem_hooks_of_its_host() {
    let dir = fixture("oem-hooks");
    member_vendors(&dir, &["brands/x"]);
    let host = dir.join("a/config.toml");
    let text = fs::read_to_string(&host).unwrap();
    fs::write(&host, format!("{text}[oem_hooks]\ntype = \"bool\"\n")).unwrap();
    // Of the host's own vendor, and of a member vendor.
    contributor(&dir, "ours", "y", "a");
    contributor(&dir, "brands/x/theirs", "y", "a");
    let planned = builtins(&dir, &["a", "ours", "brands/x/theirs"]);
    for id in ["ours", "brands/x/theirs"] {
        let kconfig = planned
            .iter()
            .find(|f| f.spec.name == id)
            .map(|f| &f.spec.v2)
            .unwrap()
            .kconfig()
            .unwrap();
        assert!(
            kconfig.contains("\tselect LUNAR_A_OEM_HOOKS\n"),
            "{id}: {kconfig}"
        );
    }
}

#[test]
fn contributors_share_their_host_mode_and_one_oem_per_host() {
    let dir = fixture("extends");
    member_vendors(&dir, &["oems/x", "brands/y"]);
    for id in ["oems/x/one", "oems/x/two", "brands/y/one", "ours"] {
        contributor(&dir, id, "y", "a");
    }

    // The same mode, one member vendor (twice) and a root contributor: fine.
    let planned = builtins(&dir, &["a", "oems/x/one", "oems/x/two", "ours"]);
    assert_eq!(errors(&check(&dir, &planned, "")), Vec::<&str>::new());

    // A contributor in another mode than its host.
    let planned = plan(
        &dir,
        &[
            ("a", FeatureMode::Module),
            ("ours", FeatureMode::Module),
            ("oems/x/one", FeatureMode::Builtin),
        ],
    )
    .unwrap();
    let problems = check(&dir, &planned, "");
    assert_eq!(errors(&problems).len(), 1, "{problems:?}");
    assert!(
        errors(&problems).contains(&"oems/x/one contributes to a: builtin oems/x/one cannot contribute to module a; select both in the same mode"),
        "{problems:?}"
    );

    // Two member vendors at once; an inactive one does not count.
    let planned = builtins(&dir, &["a", "oems/x/one", "brands/y/one"]);
    assert_eq!(
        errors(&check(&dir, &planned, "")),
        [
            "brands/y/one and oems/x/one both contribute to a but belong to different member vendors (lunar-y, lunar-x); only one member vendor's contributions may be active"
        ]
    );
    assert_eq!(
        errors(&check(&dir, &planned, "# CONFIG_LUNAR_Y_ONE is not set\n")),
        Vec::<&str>::new()
    );

    // A host of a member vendor: its own vendor's contributor counts as
    // one member vendor too, so another member's contributor conflicts.
    feature(&dir, "oems/x/host", "y", "");
    contributor(&dir, "oems/x/own", "y", "oems/x/host");
    contributor(&dir, "brands/y/other", "y", "oems/x/host");
    contributor(&dir, "rooted", "y", "oems/x/host");
    let planned = builtins(&dir, &["oems/x/host", "oems/x/own", "rooted"]);
    assert_eq!(errors(&check(&dir, &planned, "")), Vec::<&str>::new());
    let planned = builtins(&dir, &["oems/x/host", "oems/x/own", "brands/y/other"]);
    assert_eq!(
        errors(&check(&dir, &planned, "")),
        [
            "brands/y/other and oems/x/own both contribute to oems/x/host but belong to different member vendors (lunar-y, lunar-x); only one member vendor's contributions may be active"
        ]
    );
}

#[test]
fn contributors_need_their_host_selected_without_stock_stand_ins() {
    let dir = fixture("extends-host");
    feature(&dir, "h", "y", "[stock]\nreplaces = [\"h_stock\"]");
    feature(&dir, "off", "n", "[stock]\nreplaces = [\"off_stock\"]");
    contributor(&dir, "c", "y", "h");
    contributor(&dir, "c_off", "y", "off");
    contributor(&dir, "idle", "n", "h");
    let module = |ids: &[&str]| {
        plan(
            &dir,
            &ids.iter()
                .map(|id| (*id, FeatureMode::Module))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };

    // A module host with stock modules is still required, selected and on.
    let problems = check(&dir, &module(&["c"]), "");
    assert_eq!(
        errors(&problems),
        ["c contributes to h, which is not selected; select it in module mode"],
        "{problems:?}"
    );
    assert!(problems.iter().all(|p| p.code != "N-STOCK"), "{problems:?}");
    let problems = check(&dir, &module(&["off", "c_off"]), "");
    assert_eq!(
        errors(&problems),
        ["c_off contributes to off, which is selected but inactive (final enable is n)"],
        "{problems:?}"
    );

    // An inactive builtin contributor still needs its host.
    let planned = builtins(&dir, &["idle"]);
    assert_eq!(
        errors(&check(&dir, &planned, "")),
        ["idle contributes to h, which is not selected; select it in builtin mode"]
    );
}

/// Adds options to fixture feature `id`: its config.toml gets `options`.
fn add_options(dir: &Path, id: &str, options: &str) {
    let path = dir.join(id).join("config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str(options);
    fs::write(path, text).unwrap();
}

#[test]
fn layer_option_values_override_the_preset_of_builtin_and_module_features() {
    let dir = fixture("layer-config");
    add_options(&dir, "a", "[level]\ntype = \"int\"\n");
    add_options(&dir, "b", "[fast]\ntype = \"bool\"\n");
    let resolved = resolve(
        &dir,
        "[features]\na = { config = { level = 3 } }\nb = { mode = \"module\", config = { enable = \"m\", fast = true } }\nc = { mode = \"module\" }\n",
    )
    .unwrap();
    let a = resolved
        .planned
        .iter()
        .find(|f| f.spec.name == "a")
        .unwrap();
    let b = resolved
        .planned
        .iter()
        .find(|f| f.spec.name == "b")
        .unwrap();
    let c = resolved
        .planned
        .iter()
        .find(|f| f.spec.name == "c")
        .unwrap();
    // The preset's key keeps its place; a new key follows it.
    assert_eq!(
        a.spec.config_lines(),
        ["CONFIG_LUNAR_A=y", "CONFIG_LUNAR_A_LEVEL=3"]
    );
    assert!(a.layer_config && b.layer_config && !c.layer_config);
    assert_eq!(
        feature::module_config_args(&b.spec),
        ["CONFIG_LUNAR_B=m", "CONFIG_LUNAR_B_FAST=y"]
    );
    assert_eq!(feature::module_config_args(&c.spec), ["CONFIG_LUNAR_C=m"]);
    // A module without module_kconfig adds nothing to the fragment.
    assert_eq!(
        feature::config_fragment(&resolved.planned, &[])
            .unwrap()
            .text,
        "CONFIG_LUNAR_A=y\nCONFIG_LUNAR_A_LEVEL=3\n"
    );
}

#[test]
fn layer_option_values_must_name_an_option_and_fit_its_type() {
    let dir = fixture("layer-config-invalid");
    add_options(&dir, "a", "[level]\ntype = \"int\"\n");
    let error = resolve(&dir, "[features]\na = { config = { nope = 1 } }\n").unwrap_err();
    assert!(
        error.contains(
            "profile relations: feature a: config.nope: the feature has no option nope (options: enable, level)"
        ),
        "{error}"
    );
    let error = resolve(&dir, "[features]\na = { config = { level = \"3\" } }\n").unwrap_err();
    assert!(
        error.contains(
            "profile relations: feature a: config.level: \"3\" does not fit int option level"
        ),
        "{error}"
    );
    let error = resolve(&dir, "[features]\na = { config = { enable = \"x\" } }\n").unwrap_err();
    assert!(
        error.contains("config.enable: \"x\" does not fit tristate option enable"),
        "{error}"
    );
}

#[test]
fn a_module_kconfig_module_with_layer_values_puts_its_options_in_the_fragment() {
    let dir = fixture("layer-config-kconfig");
    fs::write(dir.join("b/build.toml"), "[flags]\nmodule_kconfig = true\n").unwrap();
    add_options(&dir, "b", "[fast]\ntype = \"bool\"\n");
    let fragment = |body: &str| {
        let resolved = resolve(&dir, body).unwrap();
        feature::config_fragment(&resolved.planned, &[]).map(|f| f.text)
    };
    // Without layer values the module form gets only its make arguments.
    assert_eq!(fragment("[features]\nb = { mode = \"module\" }\n"), None);
    assert_eq!(
        fragment("[features]\nb = { mode = \"module\", config = { fast = true } }\n").unwrap(),
        "CONFIG_LUNAR_B=m\nCONFIG_LUNAR_B_FAST=y\n"
    );
    // profile show lists the same lines.
    let mut project = Project::load(&fixture_project()).unwrap();
    project.root = dir.clone();
    trust_lunar(&dir);
    let profile: Profile = toml::from_str(
        "name = \"kconfig\"\nsource = \"android16-6.12\"\n[features]\nb = { mode = \"module\", config = { fast = true } }\n",
    )
    .unwrap();
    project.profiles.insert(profile.name.clone(), profile);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let shown = show::resolve(&project, &home, "kconfig", &VendorInput::dir(dir.clone())).unwrap();
    let lines: Vec<&str> = shown.config.iter().map(|l| l.line.as_str()).collect();
    assert_eq!(lines, ["CONFIG_LUNAR_B=m", "CONFIG_LUNAR_B_FAST=y"]);
}

#[test]
fn device_layer_option_values_reach_the_feature_fragment() {
    let dir = fixture("device-layer-config");
    add_options(&dir, "a", "[level]\ntype = \"int\"\n");
    let mut project = Project::load(&fixture_project()).unwrap();
    project.root = dir.clone();
    trust_lunar(&dir);
    project.devices = Default::default();
    project
        .devices
        .socs
        .insert("test".into(), toml::from_str("").unwrap());
    project
        .devices
        .oems
        .insert("test".into(), toml::from_str("").unwrap());
    project.devices.devices.insert(
        "test".into(),
        toml::from_str(
            "soc = \"test\"\noem = \"test\"\n[kernel.\"android16-6.12\"]\nstatus = \"supported\"\nfeatures = { a = { config = { level = 2 } }, b = {} }\n",
        )
        .unwrap(),
    );
    let profile: Profile =
        toml::from_str("name = \"layered\"\nsource = \"android16-6.12\"\ndevice = \"test\"\n")
            .unwrap();
    project.profiles.insert(profile.name.clone(), profile);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());
    let shown = show::resolve(&project, &home, "layered", &input).unwrap();
    let lines: Vec<&str> = shown.config.iter().map(|l| l.line.as_str()).collect();
    assert!(lines.contains(&"CONFIG_LUNAR_A_LEVEL=2"), "{lines:?}");
}

#[test]
fn check_all_reports_the_boot_checks_of_the_devices_under_their_codes() {
    use lunar_core::build::check_all::{self, Request, Section, Status};
    use lunar_core::build::problem::Level;
    let dir = fixture("device-boot");
    let path = dir.join("a/manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace(
            "[preset]",
            "[boot]\ncmdline = { size = { min = 720 } }\nstock_os = [\"test/os1\"]\n\n[preset]",
        ),
    )
    .unwrap();
    let mut project = Project::load(&fixture_project()).unwrap();
    project.root = dir.clone();
    trust_lunar(&dir);
    project.profiles.clear();
    project.devices = Default::default();
    project
        .devices
        .socs
        .insert("test".into(), toml::from_str("").unwrap());
    project
        .devices
        .oems
        .insert("test".into(), toml::from_str("").unwrap());
    project.devices.devices.insert(
        "test".into(),
        toml::from_str(
            "soc = \"test\"\noem = \"test\"\n[kernel.\"android16-6.12\"]\nstatus = \"supported\"\nfeatures = { a = {} }\ncmdline = { size = \"512\" }\n",
        )
        .unwrap(),
    );
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let run = |vendor: &Path, status: Status| {
        let all = check_all::run(
            &project,
            &home,
            &Request {
                lock: &lunar_core::config::lock::Lock::default(),
                vendor: &VendorInput::dir(vendor),
                strict: true,
                offline: true,
                only: &[Section::Devices],
                today: lunar_core::source::version::Date::today_utc(),
            },
        )
        .unwrap();
        assert_eq!(all.status, status);
        all.sections[0]
            .problems
            .iter()
            .map(|p| (p.code.clone(), p.level, p.message.clone()))
            .collect::<Vec<_>>()
    };
    // A boot check is an error and fails the section.
    let found = run(&dir, Status::Fail);
    assert_eq!(
        found
            .iter()
            .map(|(code, level, _)| (code.as_str(), *level))
            .collect::<Vec<_>>(),
        [
            ("E-BOOT-CMDLINE", Level::Error),
            ("N-UNCHECKED", Level::Note)
        ],
        "{found:?}"
    );
    assert!(found[0].2.contains("a needs size >= 720 on the kernel command line, but boards/device/test/device.toml gives size=512"), "{found:?}");
    // Without the vendor source the boot checks do not run; the section
    // still passes.
    let found = run(&dir.join("missing"), Status::Pass);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        (found[0].0.as_str(), found[0].1),
        ("N-UNCHECKED", Level::Note)
    );
    assert!(
        found[0].2.contains("the vendor source cannot be read"),
        "{found:?}"
    );
}

#[test]
fn profile_show_checks_the_boot_environment_with_the_profile_layer() {
    let dir = fixture("profile-boot");
    let path = dir.join("a/manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace(
            "[preset]",
            "[boot]\ncmdline = { size = { min = 720 } }\n\n[preset]",
        ),
    )
    .unwrap();
    let mut project = Project::load(&fixture_project()).unwrap();
    project.root = dir.clone();
    trust_lunar(&dir);
    project.devices = Default::default();
    project
        .devices
        .socs
        .insert("test".into(), toml::from_str("").unwrap());
    project
        .devices
        .oems
        .insert("test".into(), toml::from_str("").unwrap());
    project.devices.devices.insert(
        "test".into(),
        toml::from_str(
            "soc = \"test\"\noem = \"test\"\n[kernel.\"android16-6.12\"]\nstatus = \"supported\"\nfeatures = { a = {} }\ncmdline = { size = \"512\" }\n",
        )
        .unwrap(),
    );
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());
    for (cmdline, warned) in [("", true), ("cmdline = { size = \"1024\" }\n", false)] {
        let profile: Profile = toml::from_str(&format!(
            "name = \"booted\"\nsource = \"android16-6.12\"\ndevice = \"test\"\n{cmdline}"
        ))
        .unwrap();
        project.profiles.insert(profile.name.clone(), profile);
        let shown = show::resolve(&project, &home, "booted", &input).unwrap();
        assert_eq!(
            shown
                .warnings
                .iter()
                .any(|w| w.starts_with("E-BOOT-CMDLINE error ")),
            warned,
            "{:?}",
            shown.warnings
        );
    }
}

/// The line of the first line of `text` that contains `needle`, from 1.
fn line_of(text: &str, needle: &str) -> usize {
    text.lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not in {text}"))
        + 1
}

/// A project with one device layer and a profile on it, loaded from disk
/// so that the board files have lines: the files and their texts.
fn origin_project(dir: &Path) -> (Project, [(&'static str, String); 2]) {
    let root = fixture_project();
    fs::copy(root.join("lunar.toml"), dir.join("lunar.toml")).unwrap();
    trust_lunar(dir);
    fs::copy(root.join("toolchains.toml"), dir.join("toolchains.toml")).unwrap();
    for sub in ["sources", "releases"] {
        let target = dir.join(sub);
        fs::create_dir_all(&target).unwrap();
        for entry in fs::read_dir(root.join(sub)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
            }
        }
    }
    let device = "soc = \"v/s\"\noem = \"o\"\n\n[kernel.\"android16-6.12\"]\nstatus = \"supported\"\ncmdline = { size = \"512\" }\n\n[kernel.\"android16-6.12\".features]\na = { mode = \"module\", params = { level = 3 } }\n".to_string();
    let profile = "name = \"booted\"\nsource = \"android16-6.12\"\ndevice = \"d\"\nstock = \"1.0\"\n\n[defconfig]\nORIGIN_TEST = \"y\"\n\n[cmdline]\nloglevel = \"3\"\n".to_string();
    let files = [
        ("boards/device/d/device.toml", device),
        ("profiles/booted.toml", profile),
    ];
    for (file, text) in files.iter().map(|(f, t)| (*f, t.as_str())).chain([
        ("boards/soc/v/s.toml", ""),
        ("boards/oem/o/oem.toml", ""),
        ("boards/oem/o/os/os1.toml", ""),
        ("boards/device/d/stock/1.0.toml", "os = \"os1\"\n"),
    ]) {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let manifest = dir.join("a/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("license = { spdx = \"GPL-2.0-only\" }\n", ""),
    )
    .unwrap();
    fs::write(
        dir.join("a/build.toml"),
        "[[object]]\nname = \"amod\"\nsources = [\"amod.c\"]\nwhen = \"enable\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("a/amod.c"),
        "// SPDX-License-Identifier: GPL-2.0\nstatic unsigned int level;\nmodule_param(level, uint, 0);\nMODULE_PARM_DESC(level, \"Set the level.\");\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("a/abi")).unwrap();
    fs::write(
        dir.join("a/abi/surface.txt"),
        "# @generated by lunar. Do not edit; run \"lunar vendor bless\" to regenerate.\nparam\tlevel\t0000\n",
    )
    .unwrap();
    (Project::load(dir).unwrap(), files)
}

#[test]
fn profile_show_origin_gives_the_board_file_lines_and_resolved_leaves_them_out() {
    let dir = fixture("profile-origin");
    let (project, [(device_path, device), (profile_path, profile)]) = origin_project(&dir);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());

    let shown = show::resolve_with_origin(&project, &home, "booted", &input).unwrap();
    let a = shown.features.iter().find(|f| f.id == "a").unwrap();
    assert_eq!(
        (a.origin.file.as_str(), a.origin.line),
        (device_path, Some(line_of(&device, "a = {")))
    );
    let mode = a.mode_origin.as_ref().unwrap();
    assert_eq!(
        (mode.file.as_str(), mode.line),
        (device_path, Some(line_of(&device, "a = {")))
    );
    assert_eq!(a.params[0].key, "level");
    assert_eq!(a.params[0].line, Some(line_of(&device, "level = 3")));
    let config = shown
        .config
        .iter()
        .find(|l| l.line == "CONFIG_ORIGIN_TEST=y")
        .unwrap();
    assert_eq!(
        (config.origin.file.as_str(), config.origin.line),
        (profile_path, Some(line_of(&profile, "ORIGIN_TEST")))
    );
    let cmdline: Vec<(String, &str, Option<usize>)> = shown
        .cmdline
        .iter()
        .map(|arg| (arg.render(), arg.source.as_str(), arg.line))
        .collect();
    assert_eq!(
        cmdline,
        [
            (
                "size=512".to_string(),
                "device",
                Some(line_of(&device, "size ="))
            ),
            (
                "loglevel=3".to_string(),
                "profile",
                Some(line_of(&profile, "loglevel"))
            ),
            (
                "amod.level=3".to_string(),
                "params",
                Some(line_of(&device, "level = 3"))
            ),
        ]
    );

    // In JSON the board file line of a fragment line does not replace its
    // text: each object has one `line` key, and both values are there.
    for item in &shown.config {
        let text = serde_json::to_string(item).unwrap();
        assert_eq!(text.matches("\"line\":").count(), 1, "{text}");
    }
    let value = serde_json::to_value(&shown).unwrap();
    let config = value["config"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["line"] == "CONFIG_ORIGIN_TEST=y")
        .unwrap();
    assert_eq!(
        config["file_line"],
        serde_json::json!(line_of(&profile, "ORIGIN_TEST"))
    );
    let a = value["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "a")
        .unwrap();
    assert_eq!(a["file_line"], serde_json::json!(line_of(&device, "a = {")));

    // `--resolved` has the same items and values without the lines.
    let resolved = show::resolve(&project, &home, "booted", &input).unwrap();
    let json = serde_json::to_string(&resolved).unwrap();
    // A config line's `line` is its text; a board file line is a number.
    assert!(
        !json
            .split("\"line\":")
            .skip(1)
            .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit())),
        "{json}"
    );
    assert!(!json.contains("\"mode_origin\":"), "{json}");
    assert_eq!(
        resolved
            .cmdline
            .iter()
            .map(|arg| arg.render())
            .collect::<Vec<_>>(),
        ["size=512", "loglevel=3", "amod.level=3"]
    );
    assert_eq!(resolved.features.len(), shown.features.len());
}

#[test]
fn an_origin_without_a_line_serializes_as_before() {
    // `lunar explain` and `profile show --resolved` write origins without
    // lines: their JSON keeps the keys it had.
    let origin = show::ItemOrigin {
        layer: "profile".to_string(),
        file: "profiles/p.toml".to_string(),
        line: None,
    };
    assert_eq!(
        serde_json::to_value(&origin).unwrap(),
        serde_json::json!({ "layer": "profile", "file": "profiles/p.toml" })
    );
}

#[test]
fn a_profile_without_device_merges_its_cmdline_and_feature_params() {
    let dir = fixture("profile-own-cmdline");
    let (mut project, _) = origin_project(&dir);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let input = VendorInput::dir(dir.clone());
    for (level, cmdline, warned) in [
        ("3", vec!["loglevel=3", "amod.level=3"], false),
        ("-1", vec!["loglevel=3"], true),
    ] {
        let profile: Profile = toml::from_str(&format!(
            "name = \"own\"\nsource = \"android16-6.12\"\ncmdline = {{ loglevel = \"3\" }}\nfeatures = {{ a = {{ params = {{ level = {level} }} }} }}\n"
        ))
        .unwrap();
        project.profiles.insert(profile.name.clone(), profile);
        let shown = show::resolve(&project, &home, "own", &input).unwrap();
        assert_eq!(
            shown
                .cmdline
                .iter()
                .map(|arg| arg.render())
                .collect::<Vec<_>>(),
            cmdline
        );
        assert_eq!(
            shown
                .warnings
                .iter()
                .any(|w| w.starts_with("E-PARAM error ")),
            warned,
            "{:?}",
            shown.warnings
        );
    }
}

#[test]
fn a_device_needs_no_setting_for_an_implicit_param() {
    let dir = fixture("device-implicit-param");
    let (_, [(device_path, device), _]) = origin_project(&dir);
    fs::write(
        dir.join(device_path),
        device.replace(", params = { level = 3 }", ""),
    )
    .unwrap();
    let project = Project::load(&dir).unwrap();
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    let shown = show::resolve(&project, &home, "booted", &VendorInput::dir(dir)).unwrap();
    assert!(shown.features.iter().any(|feature| feature.id == "a"));
    assert_eq!(
        shown
            .cmdline
            .iter()
            .map(|arg| arg.render())
            .collect::<Vec<_>>(),
        ["size=512", "loglevel=3"]
    );
    assert!(
        !shown.warnings.iter().any(|w| w.starts_with("E-PARAM")),
        "{:?}",
        shown.warnings
    );
}

fn set_modes(dir: &Path, id: &str, modes: &str) {
    let path = dir.join(id).join("manifest.toml");
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replace(
        "modes = [\"builtin\", \"module\"]",
        &format!("modes = {modes}"),
    );
    fs::write(path, text).unwrap();
}

#[test]
fn module_optional_builtin_only_target_is_not_a_hard_dependency() {
    let dir = fixture("optional-builtin-only");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    set_modes(&dir, "b", "[\"builtin\"]");
    let source = ("a", FeatureMode::Module);
    let target = ("b", FeatureMode::Builtin);

    // Not selected, or selected with its final enable n: no import, no error.
    let problems = check(&dir, &plan(&dir, &[source]).unwrap(), "");
    assert!(errors(&problems).is_empty(), "{problems:?}");
    assert!(
        !problems.iter().any(|p| p.code == "N-STOCK"),
        "{problems:?}"
    );
    feature(&dir, "b", "n", "");
    set_modes(&dir, "b", "[\"builtin\"]");
    let problems = check(&dir, &plan(&dir, &[source, target]).unwrap(), "");
    assert!(errors(&problems).is_empty(), "{problems:?}");

    // Active: ordered before the source, still no error.
    feature(&dir, "b", "y", "");
    set_modes(&dir, "b", "[\"builtin\"]");
    let planned = plan(&dir, &[source, target]).unwrap();
    assert_eq!(ids(&planned), ["b", "a"]);
    assert!(errors(&check(&dir, &planned, "")).is_empty());
}

#[test]
fn module_optional_dual_mode_or_stock_target_stays_a_hard_dependency() {
    let dir = fixture("optional-builtin-only-exceptions");
    feature(&dir, "a", "y", "optional = [\"b\"]");
    let source = ("a", FeatureMode::Module);

    // A target that can also be a module still has to be active.
    let problems = check(&dir, &plan(&dir, &[source]).unwrap(), "");
    assert_eq!(
        errors(&problems),
        ["optional chain a -> b: b is not selected"]
    );

    // A built-in-only target that replaces a stock module keeps the stock rules.
    feature(&dir, "b", "y", "[stock]\nreplaces = [\"stock_b\"]");
    set_modes(&dir, "b", "[\"builtin\"]");
    let problems = check(&dir, &plan(&dir, &[source]).unwrap(), "");
    assert!(errors(&problems).is_empty(), "{problems:?}");
    assert_eq!(
        problems
            .iter()
            .filter(|p| p.code == "N-STOCK")
            .map(|p| p.message.as_str())
            .collect::<Vec<_>>(),
        ["a optional b: satisfied by stock module(s) stock_b"]
    );
}
