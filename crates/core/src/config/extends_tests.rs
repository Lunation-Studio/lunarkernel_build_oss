// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

use super::*;
use crate::config::FeatureMode;

/// A scratch project root with `files` (path under `profiles/`, text).
fn root(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunar-extends-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in files {
        let path = dir.join(PROFILES_DIR).join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

/// The profiles of `files` and the problems of reading them.
fn load_files(name: &str, files: &[(&str, &str)]) -> (BTreeMap<String, Profile>, Vec<String>) {
    let dir = root(name, files);
    let mut problems = Vec::new();
    let profiles = load(&dir, &mut problems);
    let _ = fs::remove_dir_all(&dir);
    (profiles, problems)
}

fn loaded(name: &str, files: &[(&str, &str)]) -> BTreeMap<String, Profile> {
    let (profiles, problems) = load_files(name, files);
    assert!(problems.is_empty(), "{problems:?}");
    profiles
}

fn names(profile: &Profile) -> Vec<&str> {
    profile.features.iter().map(|f| f.name.as_str()).collect()
}

const BASE: &str = r#"
name = "base"
source = "android16-6.12"
tag = "v1"
features = ["core/info", "fs/demo_stats"]
patches = ["a"]
[defconfig]
ALPHA = "y"
BETA = "m"
[cmdline]
loglevel = "3"
quiet = true
"#;

#[test]
fn a_profile_without_extends_is_its_only_part() {
    let profiles = loaded("single", &[("base.toml", BASE)]);
    let base = &profiles["base"];
    assert_eq!(base.parts().len(), 1);
    assert_eq!(base.parts()[0].file(), "profiles/base.toml");
    assert_eq!(
        base.feature_origin("fs/demo_stats"),
        Some(("profiles/base.toml".to_string(), Some(5)))
    );
    assert_eq!(
        base.defconfig_origin("BETA"),
        Some(("profiles/base.toml".to_string(), Some(9)))
    );
}

#[test]
fn profiles_in_subdirectories_are_named_by_their_path() {
    let profiles = loaded(
        "subdir",
        &[
            (
                "test/sched-base.toml",
                &BASE.replace("\"base\"", "\"test/sched-base\""),
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"test/sched-base\"\n",
            ),
        ],
    );
    assert_eq!(profiles["child"].source, "android16-6.12");
    assert_eq!(
        profiles["test/sched-base"].file(),
        "profiles/test/sched-base.toml"
    );
    assert!(is_profile_name("test/sched-base") && !is_profile_name("test/../x"));
}

#[test]
fn a_scalar_of_the_child_replaces_the_parent_one() {
    let profiles = loaded(
        "scalar",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\ntag = \"v2\"\n",
            ),
        ],
    );
    let child = &profiles["child"];
    assert_eq!(child.name, "child");
    assert_eq!(child.extends.as_deref(), Some("base"));
    assert_eq!(child.tag, "v2");
    // Not written by the child: the parent's.
    assert_eq!(child.source, "android16-6.12");
    assert_eq!(
        child.parts().iter().map(Profile::file).collect::<Vec<_>>(),
        ["profiles/base.toml", "profiles/child.toml"]
    );
}

#[test]
fn a_default_the_child_does_not_write_keeps_the_parent_value() {
    // `tag` defaults to "latest" and `force_module_load` to false: the child
    // writes neither, so the parent's values stay.
    let profiles = loaded(
        "defaults",
        &[
            (
                "base.toml",
                &format!("{BASE}[unsafe]\nforce_module_load = true\n"),
            ),
            ("child.toml", "name = \"child\"\nextends = \"base\"\n"),
            (
                "off.toml",
                "name = \"off\"\nextends = \"base\"\n[unsafe]\nforce_module_load = false\n",
            ),
        ],
    );
    assert_eq!(profiles["child"].tag, "v1");
    let force = |name: &str| {
        profiles[name].unsafe_keys["force_module_load"]
            .get_ref()
            .as_bool()
            .unwrap()
    };
    assert!(force("child"));
    assert!(!force("off"));
}

#[test]
fn tables_merge_by_key_with_the_child_value_winning() {
    let profiles = loaded(
        "tables",
        &[
            (
                "base.toml",
                &format!("{BASE}[package.ak3]\nkernel_string = \"Base\"\nimage = \"Image.gz\"\n"),
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\n[defconfig]\nGAMMA = \"y\"\nALPHA = \"n\"\n[cmdline]\nloglevel = \"7\"\n[package.ak3]\nkernel_string = \"Child\"\n",
            ),
        ],
    );
    let child = &profiles["child"];
    let lines = crate::build::profile_defconfig_lines(child);
    let defconfig: Vec<(&str, &str)> = lines
        .iter()
        .map(|line| line.as_str())
        .map(|line| {
            line.strip_prefix("CONFIG_")
                .unwrap()
                .split_once('=')
                .unwrap()
        })
        .collect();
    // ALPHA keeps its place with the child's value; GAMMA follows.
    assert_eq!(defconfig, [("ALPHA", "n"), ("BETA", "m"), ("GAMMA", "y")]);
    assert_eq!(
        child.defconfig_origin("ALPHA"),
        Some(("profiles/child.toml".to_string(), Some(5)))
    );
    assert_eq!(
        child.defconfig_origin("BETA"),
        Some(("profiles/base.toml".to_string(), Some(9)))
    );
    assert_eq!(
        child.cmdline["loglevel"].get_ref().render("loglevel"),
        "loglevel=7"
    );
    assert!(child.cmdline.contains_key("quiet"));
    let ak3 = child.package.ak3.as_ref().unwrap();
    assert_eq!(ak3.kernel_string, "Child");
    assert_eq!(ak3.image, crate::config::Ak3Image::ImageGz);
}

#[test]
fn features_append_the_child_after_the_parent_keeping_the_first_place() {
    let profiles = loaded(
        "features",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nfeatures = [\"mm/compact\", { name = \"core/info\", mode = \"module\" }]\n",
            ),
        ],
    );
    let child = &profiles["child"];
    assert_eq!(names(child), ["core/info", "fs/demo_stats", "mm/compact"]);
    // The child's mode wins; the place and origin are the parent's.
    assert_eq!(child.features[0].mode, FeatureMode::Module);
    assert_eq!(
        child.feature_origin("core/info").unwrap().0,
        "profiles/base.toml"
    );
    assert_eq!(
        child.feature_origin("mm/compact").unwrap().0,
        "profiles/child.toml"
    );
    let (_, features) = crate::config::device::profile_layer(child);
    let info = features.iter().find(|f| f.name == "core/info").unwrap();
    assert_eq!(info.origin.file, "profiles/base.toml");
    assert_eq!(
        info.mode_origin.as_ref().unwrap().0.file,
        "profiles/child.toml"
    );
}

#[test]
fn feature_tables_merge_settings_by_key() {
    let base = "name = \"base\"\nsource = \"android16-6.12\"\n[features.\"core/info\"]\nconfig = { a = 1, b = 2 }\n[features.\"fs/demo_stats\"]\n";
    let child = "name = \"child\"\nextends = \"base\"\n[features.\"core/info\"]\nmode = \"module\"\nconfig = { b = 3, c = 4 }\n[features.\"aa/first\"]\n";
    let profiles = loaded(
        "feature-tables",
        &[("base.toml", base), ("child.toml", child)],
    );
    let child = &profiles["child"];
    assert!(child.features.is_table());
    assert_eq!(names(child), ["aa/first", "core/info", "fs/demo_stats"]);
    let info = child.features.entry("core/info").unwrap();
    assert_eq!(info.mode, Some(FeatureMode::Module));
    let config: Vec<(&str, String)> = info
        .config
        .iter()
        .map(|s| (s.key.as_str(), s.value.to_string()))
        .collect();
    assert_eq!(
        config,
        [
            ("a", "1".to_string()),
            ("b", "3".to_string()),
            ("c", "4".to_string())
        ]
    );
}

#[test]
fn features_written_as_a_table_and_an_array_in_one_chain_are_a_problem() {
    let child =
        "name = \"child\"\nextends = \"base\"\n[features.\"zz/last\"]\n[features.\"aa/first\"]\n";
    let (_, problems) = load_files("mixed", &[("base.toml", BASE), ("child.toml", child)]);
    assert_eq!(
        problems,
        [
            "profiles/child.toml: features are a table in profiles/child.toml and an array in profiles/base.toml: write them the same way in every profile of the extends chain"
        ]
    );
    // A child that lists no features may extend either form.
    loaded(
        "mixed-empty",
        &[
            ("base.toml", BASE),
            ("child.toml", "name = \"child\"\nextends = \"base\"\n"),
        ],
    );
}

#[test]
fn the_deprecated_config_lines_follow_one_another() {
    let profiles = loaded(
        "config-lines",
        &[
            (
                "base.toml",
                "name = \"base\"\nsource = \"android16-6.12\"\nconfig = [\"CONFIG_A=y\", \"CONFIG_B=y\"]\n",
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nconfig = [\"CONFIG_A=n\"]\n",
            ),
        ],
    );
    let child = &profiles["child"];
    let lines: Vec<&str> = child.config.iter().map(String::as_str).collect();
    // In a build the later line for a symbol wins.
    assert_eq!(lines, ["CONFIG_A=y", "CONFIG_B=y", "CONFIG_A=n"]);
    assert_eq!(child.config_entry_file("CONFIG_A=n"), "profiles/child.toml");
    assert_eq!(child.config_entry_file("CONFIG_B=y"), "profiles/base.toml");
}

#[test]
fn uname_is_one_value_the_child_replaces_whole() {
    let profiles = loaded(
        "uname",
        &[
            (
                "base.toml",
                "name = \"base\"\nsource = \"android16-6.12\"\nuname = { stock = \"android16-1\" }\n",
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nuname = \"lunar\"\n",
            ),
            ("keep.toml", "name = \"keep\"\nextends = \"base\"\n"),
        ],
    );
    assert_eq!(profiles["child"].uname, crate::config::UnameMode::Lunar);
    assert_eq!(
        profiles["keep"].uname,
        crate::config::UnameMode::Stock("android16-1".to_string())
    );
}

#[test]
fn other_lists_append_the_child_new_entries() {
    let profiles = loaded(
        "lists",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\npatches = [\"b\", \"a\"]\n",
            ),
        ],
    );
    let child = &profiles["child"];
    assert_eq!(child.patches, ["a", "b"]);
}

#[test]
fn exclude_of_the_child_removes_parent_features() {
    let profiles = loaded(
        "exclude",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nexclude = [\"fs/demo_stats\"]\n",
            ),
        ],
    );
    let child = &profiles["child"];
    assert_eq!(names(child), ["core/info"]);
    let mut problems = Vec::new();
    child.validate(
        "child",
        &BTreeMap::new(),
        &mut crate::config::Problems::new(&mut problems, "f"),
    );
    assert!(
        !problems.iter().any(|p| p.contains("exclude needs")),
        "{problems:?}"
    );
}

#[test]
fn exclude_that_matches_no_parent_feature_is_a_problem() {
    let (_, problems) = load_files(
        "exclude-unmatched",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nexclude = [\"fs/demo_statss\"]\n",
            ),
        ],
    );
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("exclude fs/demo_statss matches no feature"),
        "{problems:?}"
    );
}

#[test]
fn a_feature_a_parent_excludes_cannot_be_listed_again() {
    let (_, problems) = load_files(
        "exclude-relisted",
        &[
            ("base.toml", BASE),
            (
                "mid.toml",
                "name = \"mid\"\nextends = \"base\"\nexclude = [\"fs/demo_stats\"]\n",
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"mid\"\nfeatures = [\"fs/demo_stats\"]\n",
            ),
        ],
    );
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with("profiles/child.toml: profiles/child.toml lists feature fs/demo_stats, which profiles/mid.toml excludes"),
        "{problems:?}"
    );
}

#[test]
fn chains_of_five_merge_and_longer_ones_are_rejected() {
    let files = [
        ("base.toml", BASE),
        (
            "mid.toml",
            "name = \"mid\"\nextends = \"base\"\ntag = \"mid\"\n",
        ),
        (
            "top.toml",
            "name = \"top\"\nextends = \"mid\"\nfeatures = [\"mm/compact\"]\n",
        ),
        ("deep.toml", "name = \"deep\"\nextends = \"top\"\n"),
        ("fifth.toml", "name = \"fifth\"\nextends = \"deep\"\n"),
        ("sixth.toml", "name = \"sixth\"\nextends = \"fifth\"\n"),
    ];
    let (profiles, problems) = load_files("chain", &files);
    let fifth = &profiles["fifth"];
    assert_eq!(fifth.tag, "mid");
    assert_eq!(names(fifth), ["core/info", "fs/demo_stats", "mm/compact"]);
    assert_eq!(fifth.parts().len(), 5);
    assert!(!profiles.contains_key("sixth"));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains(
            "extends chain sixth -> fifth -> deep -> top -> mid -> base has more than 5 profiles"
        ),
        "{problems:?}"
    );
}

fn tag_sources() -> BTreeMap<String, Source> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project");
    ["android16-6.12", "android17-6.18"]
        .into_iter()
        .map(|id| {
            let text = fs::read_to_string(project.join(format!("sources/{id}.toml"))).unwrap();
            (id.to_owned(), toml::from_str(&text).unwrap())
        })
        .collect()
}

#[test]
fn a_unique_tag_supplies_source_and_a_child_can_switch_it() {
    let profiles = loaded(
        "tag-source",
        &[
            (
                "base.toml",
                "name = \"base\"\ntag = \"android16-6.12-pin\"\n",
            ),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\ntag = \"android17-6.18-pin\"\n",
            ),
            (
                "latest.toml",
                "name = \"latest\"\nextends = \"child\"\ntag = \"latest\"\n",
            ),
        ],
    );
    let sources = tag_sources();
    for (name, expected) in [
        ("base", "android16-6.12"),
        ("child", "android17-6.18"),
        ("latest", "android17-6.18"),
    ] {
        assert_eq!(
            resolve_source(name, profiles[name].parts(), &sources).unwrap(),
            expected
        );
    }
}

#[test]
fn latest_and_ambiguous_or_unmatched_tags_still_need_a_source() {
    let mut sources = tag_sources();
    let Repo::Git { tag_glob, .. } = &mut sources.get_mut("android17-6.18").unwrap().repo else {
        panic!("fixture needs git");
    };
    *tag_glob = Some("*".to_owned());
    for tag in ["latest", "android16-6.12-pin"] {
        assert_eq!(source_for_tag(tag, &sources), None, "{tag}");
        let root = parse(&format!("name = \"root\"\ntag = {tag:?}")).unwrap();
        assert_eq!(resolve_source("root", &[root], &sources).unwrap(), "");
    }
    let mut sources = tag_sources();
    assert_eq!(source_for_tag("unmatched", &sources), None);
    sources.remove("android16-6.12");
    assert_eq!(source_for_tag("android16-6.12-pin", &sources), None);
}

#[test]
fn a_source_that_disagrees_with_the_tag_is_located_at_the_write() {
    let profiles = loaded(
        "source-conflict",
        &[
            (
                "base.toml",
                "name = \"base\"\ntag = \"android16-6.12-pin\"\n",
            ),
            (
                "child.toml",
                "name = \"different-name\"\nextends = \"base\"\nsource = \"android17-6.18\"\n",
            ),
        ],
    );
    let sources = tag_sources();
    let err = resolve_source("child", profiles["child"].parts(), &sources).unwrap_err();
    assert_eq!(err.details.code, Some(codes::E_DERIVED));
    assert_eq!(
        err.details.at_ref().unwrap(),
        "profiles/child.toml:3: source"
    );
    assert!(
        err.to_string()
            .contains("belongs to source \"android16-6.12\"")
    );
}

#[test]
fn a_cycle_is_rejected() {
    let (profiles, problems) = load_files(
        "cycle",
        &[
            (
                "a.toml",
                "name = \"a\"\nextends = \"b\"\nsource = \"android16-6.12\"\n",
            ),
            ("b.toml", "name = \"b\"\nextends = \"a\"\n"),
        ],
    );
    assert!(profiles.is_empty());
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].contains("extends forms a cycle: a -> b -> a"),
        "{problems:?}"
    );
}

#[test]
fn a_missing_or_broken_parent_is_reported() {
    let (profiles, problems) = load_files(
        "missing",
        &[
            ("child.toml", "name = \"child\"\nextends = \"nope\"\n"),
            ("broken.toml", "name = \"broken\"\nsource = \n"),
            ("child2.toml", "name = \"child2\"\nextends = \"broken\"\n"),
        ],
    );
    assert!(profiles.is_empty());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("extends \"nope\", but profiles/nope.toml does not exist")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("extends \"broken\", which cannot be read")),
        "{problems:?}"
    );
}

#[test]
fn a_repeat_in_the_child_own_list_is_a_problem() {
    let (_, problems) = load_files(
        "repeat",
        &[
            ("base.toml", BASE),
            (
                "child.toml",
                "name = \"child\"\nextends = \"base\"\nfeatures = [\"mm/compact\", \"mm/compact\"]\n",
            ),
        ],
    );
    assert_eq!(
        problems,
        ["profiles/child.toml: features lists \"mm/compact\" more than once"]
    );
}

#[test]
fn a_missing_source_is_reported_after_the_merge() {
    let profiles = loaded("no-source", &[("p.toml", "name = \"p\"\n")]);
    let mut problems = Vec::new();
    profiles["p"].validate(
        "p",
        &BTreeMap::new(),
        &mut crate::config::Problems::new(&mut problems, "f"),
    );
    assert!(
        problems.iter().any(|p| p.contains("source is missing")),
        "{problems:?}"
    );
}
