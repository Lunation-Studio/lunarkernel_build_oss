use std::path::Path;

use super::*;
use crate::build::levels::{self, Levels, Setting};
use crate::config::Flavor;

fn fixture() -> Project {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project");
    Project::load(&root).unwrap()
}

fn profile(text: &str) -> Profile {
    extends::parse(text).unwrap()
}

fn values(base: &str, child: Option<&str>) -> Vec<Problem> {
    let mut project = fixture();
    let base = profile(base);
    project.profiles.insert(base.name.clone(), base.clone());
    let part = if let Some(text) = child {
        let part = profile(text);
        let parts = vec![base, part.clone()];
        let mut problems = Vec::new();
        let mut merged = extends::merge(parts, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        merged.source = extends::resolve_source(&part.name, merged.parts(), &project.sources)
            .unwrap()
            .to_owned();
        project.profiles.insert(part.name.clone(), merged);
        part
    } else {
        base
    };
    let id = &project.profiles[&part.name].source;
    let mut audit = Audit::default();
    audit.values(&project, &part, &project.sources[id]);
    audit.findings().collect()
}

fn keys(problems: &[Problem]) -> Vec<&str> {
    problems
        .iter()
        .map(|problem| problem.message.split_whitespace().next().unwrap())
        .collect()
}

#[test]
fn reports_scalar_defaults_at_the_written_keys() {
    let problems = values(
        "name = 'base'\nsource = 'android16-6.12'\nflavor = 'gki'\ntargets = [\n'Image',\n]\nuname = 'lunar'\ntag = 'latest'\n",
        None,
    );
    assert_eq!(keys(&problems), ["flavor", "tag", "targets", "uname"]);
    assert_eq!(
        problems
            .iter()
            .map(|problem| problem.line)
            .collect::<Vec<_>>(),
        [Some(3), Some(8), Some(4), Some(7)]
    );
    assert!(
        problems
            .iter()
            .all(|problem| problem.file == "profiles/base.toml"
                && problem.is_error()
                && problem.code == codes::W_REDUNDANT)
    );
}

#[test]
fn reports_source_matched_by_tag_or_repeated_from_parent() {
    let base = "name = 'base'\nsource = 'android16-6.12'\n";
    let derived = values(&format!("{base}tag = 'android16-6.12-pin'"), None);
    assert_eq!(keys(&derived), ["source"]);
    assert_eq!(derived[0].line, Some(2));
    let inherited = values(
        base,
        Some("name = 'child'\nextends = 'base'\nsource = 'android16-6.12'"),
    );
    assert_eq!(keys(&inherited), ["source"]);
}

#[test]
fn defaults_can_override_a_parent_and_repeated_nondefaults_are_redundant() {
    let base = "name = 'base'\nsource = 'android16-6.12'\ntag = 'v1'\nuname = { stock = 'abc' }\ntargets = ['vmlinux']\n[unsafe]\nforce_module_load = true\n[package]\nak3 = { image = 'Image.gz', kernel_string = 'Example' }";
    let overrides = values(
        base,
        Some(
            "name = 'child'\nextends = 'base'\ntag = 'latest'\nuname = 'lunar'\ntargets = ['Image']\n[unsafe]\nforce_module_load = false\n[package]\nak3 = { image = 'Image' }",
        ),
    );
    assert!(overrides.is_empty(), "{overrides:?}");
    let repeats = values(
        base,
        Some(
            "name = 'child'\nextends = 'base'\ntag = 'v1'\nuname = { stock = 'abc' }\ntargets = ['vmlinux']\n[package]\nak3 = { image = 'Image.gz', kernel_string = 'Example' }",
        ),
    );
    assert_eq!(
        keys(&repeats),
        [
            "package.ak3.image",
            "package.ak3.kernel_string",
            "tag",
            "targets",
            "uname"
        ]
    );
}

#[test]
fn empty_lists_and_ak3_image_are_redundant() {
    let problems = values(
        "name = 'base'\nsource = 'android16-6.12'\nconfig = []\nfeatures = []\npatches = []\nexclude = []\n[package]\nak3 = { image = 'Image', kernel_string = 'Keep' }",
        None,
    );
    assert_eq!(
        keys(&problems),
        [
            "config",
            "exclude",
            "features",
            "package.ak3.image",
            "patches"
        ]
    );
}

const BLOCKLIST_KEYS: &str = r#"
schema = 1
name = "module-blocklist"
version = "1.0.0"
description = "Registers the blocklist keys"
table = "modules"

[keys."modules.block"]
type = "list"
items = "module"
merge = "append"
description = "Modules to block"
doc = "README.md"
since = "1.0.0"

[keys."modules.label"]
type = "list"
items = "name"
merge = "replace"
description = "A list that replaces the parent's"
doc = "README.md"
since = "1.0.0"
"#;

#[test]
fn an_empty_appending_plugin_list_is_redundant() {
    let registry = Registry::of(&[(
        toml::from_str(BLOCKLIST_KEYS).unwrap(),
        crate::plugin::keys::KeySource {
            plugin: "module-blocklist".to_owned(),
            from: "vendor:lunar".to_owned(),
            commit: None,
            dir: "plugins/module-blocklist".to_owned(),
            vendor: Some("lunar".to_owned()),
        },
    )])
    .unwrap();
    let part =
        profile("name = 'base'\nsource = 'android16-6.12'\n[modules]\nblock = []\nlabel = []\n");
    let mut audit = Audit {
        registry: Some(registry),
        ..Audit::default()
    };
    audit.plugin_keys(&part);
    let problems: Vec<_> = audit.findings().collect();
    assert_eq!(keys(&problems), ["modules.block"]);
    assert_eq!(problems[0].line, Some(4));
}

#[test]
fn a_default_false_unsafe_key_uses_the_shared_lint_level() {
    let base = "name = 'base'\nsource = 'android16-6.12'\n[unsafe]\nforce_module_load = false";
    let levels = Levels::default()
        .with_project(&BTreeMap::from([(
            codes::W_REDUNDANT.to_owned(),
            Setting::Warn,
        )]))
        .unwrap();
    let problems = levels::scoped(levels, || values(base, None));
    assert_eq!(keys(&problems), ["unsafe.force_module_load"]);
    assert_eq!(problems[0].line, Some(4));
    assert!(problems[0].downgraded);
}

#[test]
fn builtin_writes_report_the_mode_line_and_keep_module_overrides() {
    let mut audit = Audit::default();
    let before = profile(
        "name = 'base'\nfeatures = [{ name = 'parent', mode = 'module' }, 'unset', {name = 'already', mode = 'builtin'}]",
    );
    let after = profile(
        "name = 'child'\nfeatures = [\n  {name = 'parent', mode = 'builtin'},\n  {name = 'board', mode = 'builtin'},\n  {name = 'unset',\n   mode = 'builtin'},\n  {name = 'already', mode = 'builtin'},\n]",
    );
    let table = profile(
        "name = 'table'\n[features]\nabc = {mode = 'builtin', config = {enable = false}}\n",
    );
    let ids = |name: &str| vec![name.to_owned()];
    let mut modes = BTreeMap::from([("board".to_owned(), FeatureMode::Module)]);
    audit.modes(&before, &ids, &mut modes);
    audit.modes(&after, &ids, &mut modes);
    audit.modes(&table, &ids, &mut modes);
    let findings: Vec<_> = audit.findings().skip(1).collect();
    assert_eq!(
        keys(&findings),
        [
            "features.already.mode",
            "features.unset.mode",
            "features.abc.mode"
        ]
    );
    assert_eq!(findings[1].line, Some(6));
    assert!(
        findings[1]
            .message
            .contains("write \"unset\" as the feature entry")
    );
    assert!(
        findings[2]
            .message
            .contains("omit mode from the feature's table entry")
    );
}

#[test]
fn a_write_needed_in_a_descendant_is_kept() {
    let mut project = fixture();
    let base = profile("name = 'base'\nsource = 'android16-6.12'\ntargets = ['Image']\n");
    project.profiles.insert("base".to_owned(), base.clone());
    let source = project.sources["android16-6.12"].clone();
    let mut other = source.clone();
    other.flavor = Flavor::Ogki;
    other.build.targets = vec!["vmlinux".to_owned()];
    let mut audit = Audit::default();
    audit.values(&project, &base, &source);
    audit.values(&project, &base, &other);
    assert!(audit.findings().next().is_none());
}

#[test]
fn defconfig_uses_the_preceding_layer_before_the_features_fragment() {
    let base = profile("name = 'base'\n[defconfig]\nOFF = 'y'\nREDUNDANT = 'y'\nBOARD = 'y'\n");
    let child = profile("name = 'child'\n[defconfig]\nOFF = 'n'\n");
    let mut symbols = kconfig::parse_config("CONFIG_OFF=n\nCONFIG_REDUNDANT=y\nCONFIG_BOARD=y\n");
    symbols.insert("CONFIG_BOARD".to_owned(), None);
    let mut audit = Audit::default();
    audit.defconfig(&base, &mut symbols);
    audit.defconfig(&child, &mut symbols);
    let problems: Vec<_> = audit.findings().collect();
    assert_eq!(keys(&problems), ["defconfig.REDUNDANT"]);
    assert_eq!(problems[0].line, Some(4));
}
