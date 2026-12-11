// SPDX-License-Identifier: Apache-2.0
use super::*;
use std::path::Path;

use crate::build::index::IndexedFeature;
use crate::build::vendor_manifest::{AbsentVendor, IndexedVendor, VendorManifest};

/// A plugin.toml with an entry: `top` goes above `[entry]`, `requires`
/// (`[[requires]]` tables) below it.
fn plugin(name: &str, top: &str, requires: &str) -> Manifest {
    toml::from_str(&format!(
        "schema = 1\nname = \"{name}\"\nversion = \"1.0.0\"\n{top}\n[entry]\nexec = [\"run.sh\"]\n{requires}"
    ))
    .unwrap()
}

const HOOKS: &str = "hooks = [\"plan\"]\npermission = \"sandbox\"";

fn hard_plugin(name: &str) -> String {
    format!("[[requires]]\nplugin = \"{name}\"\n")
}

fn optional_plugin(name: &str) -> String {
    format!("[[requires]]\nplugin = \"{name}\"\noptional = true\nenables = \"Extra checks\"\n")
}

fn hard_feature(id: &str) -> String {
    format!("[[requires]]\nfeature = \"{id}\"\n")
}

fn optional_feature(id: &str) -> String {
    format!("[[requires]]\nfeature = \"{id}\"\noptional = true\nenables = \"Checks of {id}\"\n")
}

fn vendor(id: &str, namespace: &str, requires: &str, plugins: &[&str]) -> IndexedVendor {
    let text = format!(
        "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = {requires}\nplugins = {plugins:?}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
    );
    IndexedVendor {
        dir: namespace.to_string(),
        member_of: (id != "lunar").then(|| "lunar".to_string()),
        manifest: VendorManifest::parse(&text).unwrap(),
    }
}

const BETA_OPTIONAL: &str =
    "[\"lunar\", { id = \"lunar-beta\", namespace = \"oems/beta\", optional = true }]";

/// The vendor source: lunar (core/a, plugin core-check), lunar-acme
/// (oems/acme/x, plugins acme-hook and acme-check), which requires lunar
/// and, as optional, lunar-beta (oems/beta/y, plugin beta-check), loaded
/// or not.
fn source(beta_loaded: bool) -> VendorIndex {
    let mut index = VendorIndex::default();
    index.vendors = vec![
        vendor("lunar", "", "[]", &["tools/core-check"]),
        vendor(
            "lunar-acme",
            "oems/acme",
            BETA_OPTIONAL,
            &["oems/acme/acme-hook", "oems/acme/acme-check"],
        ),
    ];
    let mut features = vec!["core/a", "oems/acme/x"];
    if beta_loaded {
        index.vendors.push(vendor(
            "lunar-beta",
            "oems/beta",
            "[\"lunar\"]",
            &["oems/beta/beta-check"],
        ));
        features.push("oems/beta/y");
    } else {
        index.absent = vec![AbsentVendor {
            id: "lunar-beta".to_string(),
            namespace: "oems/beta".to_string(),
            declared_by: vec!["lunar-acme".to_string()],
        }];
    }
    for id in features {
        index.features.insert(
            id.to_string(),
            IndexedFeature {
                id: id.to_string(),
                texts: BTreeMap::new(),
                paths: Vec::new(),
                aliases: Vec::new(),
                visibility: None,
                facts: Default::default(),
            },
        );
    }
    index
        .aliases
        .insert("acme-x".to_string(), vec!["oems/acme/x".to_string()]);
    index
}

fn vendor_node(manifest: &Manifest, vendor: &str) -> Node {
    Node::of_manifest(
        manifest,
        "vendor:lunar".to_string(),
        Some(vendor.to_string()),
        None,
    )
}

fn project_node(manifest: &Manifest) -> Node {
    Node::of_manifest(manifest, "project".to_string(), None, None)
}

fn joined(lines: &[String]) -> String {
    lines.join("\n")
}

fn messages(problems: &[DeclarationProblem]) -> String {
    problems
        .iter()
        .map(|p| format!("{}/{}: {}", p.vendor, p.plugin, p.message))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn an_entry_names_one_plugin_or_feature_once() {
    let problems =
        |requires: &str, top: &str| joined(&manifest_problems(&plugin("demo", top, requires)));
    assert!(problems(&hard_plugin("other"), "").is_empty());
    assert!(problems(&optional_feature("core/a"), "").is_empty());
    for (requires, wanted) in [
        (
            "[[requires]]\nplugin = \"a\"\nfeature = \"core/a\"\n",
            "needs exactly one of plugin and feature",
        ),
        (
            "[[requires]]\noptional = true\nenables = \"x\"\n",
            "needs exactly one of plugin and feature",
        ),
        ("[[requires]]\nplugin = \"Bad_Name\"\n", "must match"),
        (
            "[[requires]]\nplugin = \"demo\"\n",
            "plugin demo is this plugin",
        ),
        (
            "[[requires]]\nfeature = \"not an id\"\n",
            "is not a feature ID",
        ),
        (
            "[[requires]]\nplugin = \"a\"\noptional = true\n",
            "an optional entry needs enables",
        ),
        (
            "[[requires]]\nplugin = \"a\"\nenables = \"x\"\n",
            "enables is only for an optional entry",
        ),
        (
            "[[requires]]\nplugin = \"a\"\noptional = true\nenables = \" \"\n",
            "enables must not be empty",
        ),
        (
            "[[requires]]\nplugin = \"a\"\noptional = true\nenables = \"a\\nb\"\n",
            "one line without control characters",
        ),
    ] {
        let found = problems(requires, "");
        assert!(found.contains(wanted), "{requires}: {found}");
    }
    let long = format!(
        "[[requires]]\nplugin = \"a\"\noptional = true\nenables = \"{}\"\n",
        "x".repeat(ENABLES_LIMIT + 1)
    );
    assert!(problems(&long, "").contains("longer than 200 bytes"));
    let exact = long.replace(&"x".repeat(ENABLES_LIMIT + 1), &"x".repeat(ENABLES_LIMIT));
    assert!(problems(&exact, "").is_empty());
    let twice = format!("{}{}", hard_plugin("a"), optional_plugin("a"));
    assert!(problems(&twice, "").contains("requires[1]: plugin a is named twice"));
}

#[test]
fn a_plugin_that_manages_the_build_names_only_plugins() {
    let found = joined(&manifest_problems(&plugin(
        "hook",
        HOOKS,
        &optional_feature("core/a"),
    )));
    assert!(
        found.contains("a plugin with hooks or profile keys names only plugins"),
        "{found}"
    );
    let keys = plugin("keyed", "table = \"tune\"", &hard_feature("core/a"));
    assert!(manages_build(&keys));
    assert!(!manifest_problems(&keys).is_empty());
    assert!(manifest_problems(&plugin("hook", HOOKS, &hard_plugin("helper"))).is_empty());
}

#[test]
fn the_manifest_check_refuses_a_bad_entry() {
    let text = format!(
        "schema = 1\nname = \"demo\"\nversion = \"1\"\n[entry]\nexec = [\"run.sh\"]\n{}",
        hard_plugin("demo")
    );
    let err = crate::plugin::discover::check_named(Path::new("demo"), "demo", &text).unwrap_err();
    assert!(
        format!("{err:#}").contains("plugin demo is this plugin"),
        "{err:#}"
    );
    // Unknown keys of an entry are refused, a version among them.
    let text = format!(
        "schema = 1\nname = \"demo\"\nversion = \"1\"\n[entry]\nexec = [\"run.sh\"]\n{}version = \">=1\"\n",
        hard_plugin("other")
    );
    assert!(crate::plugin::discover::check_named(Path::new("demo"), "demo", &text).is_err());
}

#[test]
fn a_vendor_plugin_names_what_its_vendor_may_depend_on() {
    let index = source(true);
    let core = plugin(
        "core-check",
        "",
        &format!(
            "{}{}",
            optional_plugin("acme-check"),
            optional_feature("oems/acme/x")
        ),
    );
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}{}",
            hard_plugin("core-check"),
            optional_feature("oems/beta/y"),
            optional_plugin("beta-check")
        ),
    );
    let beta = plugin("beta-check", "", &hard_feature("core/a"));
    let declared = [
        Declared {
            vendor: "lunar",
            manifest: &core,
        },
        Declared {
            vendor: "lunar-acme",
            manifest: &acme,
        },
        Declared {
            vendor: "lunar-beta",
            manifest: &beta,
        },
    ];
    let found = messages(&declaration_problems(&index, &declared));
    // Upwards is refused, for plugins and features alike; downwards and an
    // optional vendor are fine.
    assert!(found.contains("lunar/core-check: requires plugin acme-check of vendor lunar-acme, which vendor lunar does not require"), "{found}");
    assert!(found.contains("lunar/core-check: requires feature oems/acme/x of vendor lunar-acme, which vendor lunar does not require"), "{found}");
    assert!(!found.contains("lunar-acme/acme-check"), "{found}");
    assert!(!found.contains("lunar-beta"), "{found}");
    // An alias and an unknown name are refused.
    let odd = plugin(
        "acme-check",
        "",
        &format!("{}{}", optional_feature("acme-x"), optional_plugin("nope")),
    );
    let found = messages(&declaration_problems(
        &index,
        &[Declared {
            vendor: "lunar-acme",
            manifest: &odd,
        }],
    ));
    assert!(found.contains("requires acme-x, an alias"), "{found}");
    assert!(found.contains("requires plugin nope, which neither vendor lunar-acme nor a vendor it requires declares"), "{found}");
}

#[test]
fn a_name_of_an_absent_optional_vendor_is_off_not_wrong() {
    let index = source(false);
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}",
            optional_plugin("beta-check"),
            hard_feature("oems/beta/y")
        ),
    );
    let declared = [Declared {
        vendor: "lunar-acme",
        manifest: &acme,
    }];
    assert_eq!(messages(&declaration_problems(&index, &declared)), "");
    // The same entry of a plugin that manages the build is wrong: what it
    // needs must be there at every build.
    let hook = plugin("acme-hook", HOOKS, &hard_plugin("beta-check"));
    let found = messages(&declaration_problems(
        &index,
        &[Declared {
            vendor: "lunar-acme",
            manifest: &hook,
        }],
    ));
    assert!(found.contains("requires plugin beta-check, which neither vendor lunar-acme nor a vendor it requires declares"), "{found}");
}

#[test]
fn a_build_closure_stays_on_hard_vendors_and_plugin_entries() {
    let index = source(true);
    let hook = plugin(
        "acme-hook",
        HOOKS,
        &format!(
            "{}{}",
            hard_plugin("acme-check"),
            optional_plugin("core-check")
        ),
    );
    let checker = plugin(
        "acme-check",
        "",
        &format!("{}{}", hard_feature("core/a"), hard_plugin("beta-check")),
    );
    let beta = plugin("beta-check", "", "");
    let core = plugin("core-check", "", "");
    let declared = [
        Declared {
            vendor: "lunar-acme",
            manifest: &hook,
        },
        Declared {
            vendor: "lunar-acme",
            manifest: &checker,
        },
        Declared {
            vendor: "lunar-beta",
            manifest: &beta,
        },
        Declared {
            vendor: "lunar",
            manifest: &core,
        },
    ];
    let found = messages(&declaration_problems(&index, &declared));
    assert!(
        found.contains(
            "lunar-acme/acme-hook: needs plugin acme-check, which has the hard entry feature core/a"
        ),
        "{found}"
    );
    assert!(found.contains("lunar-acme/acme-hook: needs plugin acme-check, whose hard entry plugin beta-check belongs to vendor lunar-beta, which vendor lunar-acme does not require without optional"), "{found}");
    // The checker on its own may name both.
    assert!(!found.contains("lunar-acme/acme-check"), "{found}");
    // A hard entry of the hook itself on the optional vendor's plugin.
    let direct = plugin("acme-hook", HOOKS, &hard_plugin("beta-check"));
    let found = messages(&declaration_problems(
        &index,
        &[
            Declared {
                vendor: "lunar-acme",
                manifest: &direct,
            },
            Declared {
                vendor: "lunar-beta",
                manifest: &beta,
            },
        ],
    ));
    assert!(found.contains("requires plugin beta-check of vendor lunar-beta in a hard entry, but vendor lunar-acme requires vendor lunar-beta only as optional"), "{found}");
}

#[test]
fn hard_plugin_entries_must_not_form_a_cycle() {
    let index = source(true);
    let a = plugin("acme-check", "", &hard_plugin("acme-hook"));
    let b = plugin(
        "acme-hook",
        "",
        &format!(
            "{}{}",
            hard_plugin("acme-check"),
            optional_plugin("core-check")
        ),
    );
    let declared = [
        Declared {
            vendor: "lunar-acme",
            manifest: &a,
        },
        Declared {
            vendor: "lunar-acme",
            manifest: &b,
        },
    ];
    let found = messages(&declaration_problems(&index, &declared));
    assert!(
        found.contains("hard plugin entries form a cycle: acme-check -> acme-hook -> acme-check"),
        "{found}"
    );
    assert_eq!(found.matches("form a cycle").count(), 1, "{found}");
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&a, "lunar-acme"));
    graph.add(vendor_node(&b, "lunar-acme"));
    let why = graph.unmet("acme-check", View::of(&index)).unwrap();
    assert!(
        why.contains("dependency cycle acme-check -> acme-hook -> acme-check"),
        "{why}"
    );
}

#[test]
fn plugin_entries_are_judged_against_the_winners() {
    let index = source(true);
    let core = plugin("core-check", "", "");
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}",
            hard_plugin("core-check"),
            optional_plugin("beta-check")
        ),
    );
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&core, "lunar"));
    graph.add(vendor_node(&acme, "lunar-acme"));
    let judged = graph.judge("acme-check", View::of(&index));
    assert_eq!(judged[0].met, Some(true));
    assert_eq!(judged[0].from.as_deref(), Some("vendor:lunar"));
    assert_eq!(judged[1].met, Some(false));
    assert!(
        judged[1]
            .why
            .as_deref()
            .unwrap()
            .contains("plugin beta-check"),
        "{judged:?}"
    );
    assert_eq!(judged[1].enables.as_deref(), Some("Extra checks"));
    // The project's override of a name wins it, and a vendor's plugin
    // still names it only when a vendor it may name declares it.
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&plugin("core-check", "", "")));
    graph.add(project_node(&plugin("acme-hook", "", "")));
    graph.add(vendor_node(&acme, "lunar-acme"));
    let core_named = plugin("core-check", "", &optional_plugin("acme-hook"));
    graph.add(vendor_node(&core_named, "lunar"));
    let judged = graph.judge("acme-check", View::of(&index));
    assert_eq!(judged[0].from.as_deref(), Some("project"));
    // core-check of lunar lost its name to the project's plugin; judge the
    // vendor's declaration through another graph.
    let mut vendors = Graph::new("test plugins");
    vendors.add(project_node(&plugin("acme-hook", "", "")));
    vendors.add(vendor_node(&core_named, "lunar"));
    let judged = vendors.judge("core-check", View::of(&index));
    assert_eq!(judged[0].met, Some(false));
    assert!(
        judged[0]
            .why
            .as_deref()
            .unwrap()
            .contains("belongs to vendor lunar-acme, which vendor lunar does not require"),
        "{judged:?}"
    );
}

#[test]
fn an_absent_vendor_turns_its_entries_off() {
    let index = source(false);
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}",
            optional_plugin("beta-check"),
            optional_feature("oems/beta/y")
        ),
    );
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&acme, "lunar-acme"));
    let judged = graph.judge("acme-check", View::of(&index));
    assert!(judged.iter().all(|j| j.met == Some(false)), "{judged:?}");
    assert!(
        judged[0]
            .why
            .as_deref()
            .unwrap()
            .contains("vendor lunar-beta is not loaded"),
        "{judged:?}"
    );
    assert!(
        judged[1]
            .why
            .as_deref()
            .unwrap()
            .contains("vendor lunar-beta is not loaded"),
        "{judged:?}"
    );
    let lines: Vec<String> = graph
        .off_lines(View::of(&index), false, |_| true)
        .into_iter()
        .map(|(_, line)| line)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with("plugin acme-check: \"Extra checks\" is off: needs plugin beta-check"),
        "{lines:?}"
    );
    // The plugin itself stays available: only optional entries are off.
    assert_eq!(graph.unmet("acme-check", View::of(&index)), None);
}

#[test]
fn a_build_decides_feature_entries() {
    let index = source(true);
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}",
            hard_feature("core/a"),
            optional_feature("oems/beta/y")
        ),
    );
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&acme, "lunar-acme"));
    // Without a build: decided by the build, which leaves the plugin
    // available and is a note only when pending ones are asked for.
    let judged = graph.judge("acme-check", View::of(&index));
    assert!(judged.iter().all(|j| j.met.is_none()), "{judged:?}");
    assert_eq!(graph.unmet("acme-check", View::of(&index)), None);
    assert!(
        graph
            .off_lines(View::of(&index), false, |_| true)
            .is_empty()
    );
    let pending = graph.off_lines(View::of(&index), true, |_| true);
    assert_eq!(pending.len(), 2);
    assert!(
        pending[0]
            .1
            .contains("decided at build time: the plugin needs feature core/a"),
        "{pending:?}"
    );
    assert_eq!(pending[0].0, "acme-check/plugin.toml");
    // With a build, only its active features count.
    let active = BTreeSet::from(["core/a".to_string()]);
    let view = View {
        index: Ok(&index),
        build: Some(Built {
            name: "build b1",
            active: Some(&active),
        }),
    };
    let judged = graph.judge("acme-check", view);
    assert_eq!(judged[0].met, Some(true));
    assert_eq!(judged[1].met, Some(false));
    assert!(
        judged[1]
            .why
            .as_deref()
            .unwrap()
            .contains("feature oems/beta/y is not active in build b1"),
        "{judged:?}"
    );
    let none = BTreeSet::new();
    let view = View {
        index: Ok(&index),
        build: Some(Built {
            name: "build b1",
            active: Some(&none),
        }),
    };
    let why = graph.unmet("acme-check", view).unwrap();
    assert!(
        why.contains("needs feature core/a: feature core/a is not active in build b1"),
        "{why}"
    );
    // An unreadable vendor source does not leave a build's entry open.
    let view = View {
        index: Err("no clone"),
        build: Some(Built {
            name: "build b1",
            active: Some(&none),
        }),
    };
    assert_eq!(graph.judge("acme-check", view)[0].met, Some(false));
    // A record of an older lunar does not say what is active.
    let view = View {
        index: Ok(&index),
        build: Some(Built {
            name: "build b0",
            active: None,
        }),
    };
    let why = graph.unmet("acme-check", view).unwrap();
    assert!(
        why.contains("build b0 was recorded before lunar said which features are active"),
        "{why}"
    );
    // Without the vendor source, a vendor's plugin cannot show that its
    // features are its vendor's to name: not met.
    let view = View {
        index: Err("no clone"),
        build: None,
    };
    let judged = graph.judge("acme-check", view);
    assert!(
        judged
            .iter()
            .filter(|j| j.feature.is_some())
            .all(|j| j.met == Some(false)
                && j.why
                    .as_deref()
                    .unwrap_or_default()
                    .contains("the vendor source was not read: no clone")),
        "{judged:?}"
    );
}

#[test]
fn feature_entries_name_feature_ids_of_the_source() {
    let index = source(true);
    let acme = plugin(
        "acme-check",
        "",
        &format!(
            "{}{}",
            optional_feature("acme-x"),
            optional_feature("oems/acme/nope")
        ),
    );
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&acme, "lunar-acme"));
    let judged = graph.judge("acme-check", View::of(&index));
    assert!(
        judged[0]
            .why
            .as_deref()
            .unwrap()
            .contains("acme-x is an alias"),
        "{judged:?}"
    );
    assert!(
        judged[1]
            .why
            .as_deref()
            .unwrap()
            .contains("there is no feature oems/acme/nope"),
        "{judged:?}"
    );
}

#[test]
fn a_build_closure_reaches_every_hard_plugin() {
    let index = source(true);
    let hook = plugin("hook", HOOKS, &hard_plugin("middle"));
    let middle = plugin("middle", "", &hard_plugin("remote"));
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&hook));
    graph.add(project_node(&middle));
    // A plugin that is missing answers no hard entry of the closure,
    // however deep.
    let found = joined(&graph.closure_problems(View::of(&index)));
    assert!(
        found.contains(
            "plugin hook (project) needs plugin middle: plugin middle needs plugin remote"
        ),
        "{found}"
    );
    // plugin list and show judge the hook the same way.
    assert!(graph.unmet("hook", View::of(&index)).is_some());
    // A hard feature entry in the closure is refused too.
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&hook));
    graph.add(project_node(&plugin("middle", "", &hard_feature("core/a"))));
    let found = joined(&graph.closure_problems(View::of(&index)));
    assert!(
        found.contains("plugin middle has the hard entry feature core/a"),
        "{found}"
    );
}

#[test]
fn a_build_closure_needs_plugins_that_run() {
    let index = source(true);
    let hook = plugin("hook", HOOKS, &hard_plugin("helper"));
    let helper = plugin("helper", "", "");
    let closure = |graph: &Graph| joined(&graph.closure_problems(View::of(&index)));
    let mut graph = Graph::new("the project's plugins");
    graph.add(project_node(&hook));
    assert!(
        closure(&graph)
            .contains("needs plugin helper: no plugin named helper among the project's plugins"),
        "{}",
        closure(&graph)
    );
    graph.add_broken("helper", "a symbolic link in its directory".to_string());
    assert!(
        closure(&graph).contains("plugin helper cannot be used: a symbolic link in its directory"),
        "{}",
        closure(&graph)
    );
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&hook));
    graph.add(Node {
        problem: Some("lunar.lock does not lock it".to_string()),
        ..vendor_node(&helper, "lunar")
    });
    assert!(
        closure(&graph).contains("plugin helper does not run: lunar.lock does not lock it"),
        "{}",
        closure(&graph)
    );
    // A hook that does not run for its own reason is checked too.
    let mut graph = Graph::new("test plugins");
    graph.add(Node {
        problem: Some("not locked".to_string()),
        ..project_node(&hook)
    });
    assert!(
        closure(&graph).contains("plugin hook (project) needs plugin helper"),
        "{}",
        closure(&graph)
    );
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&hook));
    graph.add(project_node(&helper));
    assert!(closure(&graph).is_empty());
}

#[test]
fn the_dependency_set_of_a_vendor_keeps_optional_apart() {
    let index = source(false);
    let deps = vendor_deps(&index, "lunar-acme");
    assert!(deps.may_name_hard("lunar-acme") && deps.may_name_hard("lunar"));
    assert!(deps.may_name("lunar-beta") && !deps.may_name_hard("lunar-beta"));
    assert!(!vendor_deps(&index, "lunar").may_name("lunar-acme"));
    assert_eq!(declarer(&index, "acme-check"), Some("lunar-acme"));
    assert_eq!(declarer(&index, "beta-check"), None);
}

#[test]
fn only_its_vendor_answers_for_a_vendor_plugin() {
    let index = source(true);
    let check = plugin("acme-check", "", &hard_plugin("core-check"));
    let stand_in = plugin("core-check", "", "");
    // Another vendor's plugin of the name does not stand in for the
    // plugin of lunar, missing or broken.
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&check, "lunar-acme"));
    graph.add(vendor_node(&stand_in, "lunar-beta"));
    graph.add_broken("core-check", "a symbolic link in its directory".to_string());
    let why = graph.unmet("acme-check", View::of(&index)).unwrap();
    assert!(
        why.contains("plugin core-check of vendor lunar cannot be used, and the plugin of that name from vendor:lunar does not stand in for it"),
        "{why}"
    );
    // The project's override of it does.
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&check, "lunar-acme"));
    graph.add(project_node(&stand_in));
    assert_eq!(graph.unmet("acme-check", View::of(&index)), None);
}

#[test]
fn a_plugin_that_manages_the_build_keeps_its_rules_wherever_it_is_reached() {
    let index = source(true);
    // tool (no hooks) -> hook (manages the build) -> helper: a hard
    // feature entry under hook is refused also from tool.
    let tool = plugin("tool", "", &hard_plugin("hook"));
    let hook = plugin("hook", HOOKS, &hard_plugin("helper"));
    let helper = plugin("helper", "", &hard_feature("core/a"));
    let mut graph = Graph::new("test plugins");
    for manifest in [&tool, &hook, &helper] {
        graph.add(project_node(manifest));
    }
    let why = graph.unmet("tool", View::of(&index)).unwrap();
    assert!(
        why.contains("plugin helper has the hard entry feature core/a"),
        "{why}"
    );
}

#[test]
fn a_vendor_plugin_names_only_features_its_vendor_may_name() {
    let index = source(true);
    let check = plugin("core-check", "", &optional_feature("oems/acme/x"));
    let mut graph = Graph::new("test plugins");
    graph.add(vendor_node(&check, "lunar"));
    let judged = graph.judge("core-check", View::of(&index));
    assert_eq!(judged[0].met, Some(false), "{judged:?}");
    assert!(
        judged[0].why.as_deref().unwrap_or_default().contains(
            "feature oems/acme/x belongs to vendor lunar-acme, which vendor lunar does not require"
        ),
        "{judged:?}"
    );
    // The project's plugin names any feature of the source.
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&check));
    assert_ne!(
        graph.judge("core-check", View::of(&index))[0].met,
        Some(false)
    );
}

#[test]
fn an_optional_entry_does_not_loop_back_through_its_plugin() {
    let index = source(true);
    let a = plugin("a", "", &hard_plugin("b"));
    let b = plugin("b", "", &optional_plugin("a"));
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&a));
    graph.add(project_node(&b));
    assert_eq!(graph.unmet("a", View::of(&index)), None);
    let judged = graph.judge("b", View::of(&index));
    assert_eq!(judged[0].met, Some(true), "{judged:?}");
}

#[test]
fn a_build_closure_needs_its_names_at_every_build() {
    // acme-check may name beta-check while lunar-beta is not loaded, but
    // not as a member of the closure of acme-hook.
    let index = source(false);
    let hook = plugin("acme-hook", HOOKS, &hard_plugin("acme-check"));
    let check = plugin("acme-check", "", &hard_plugin("beta-check"));
    let declared = [
        Declared {
            vendor: "lunar-acme",
            manifest: &hook,
        },
        Declared {
            vendor: "lunar-acme",
            manifest: &check,
        },
    ];
    let found = messages(&declaration_problems(&index, &declared));
    assert_eq!(
        found,
        "lunar-acme/acme-hook: needs plugin acme-check, whose hard entry plugin beta-check no loaded vendor declares"
    );
}

#[test]
fn a_chain_to_a_missing_plugin_is_off() {
    let index = source(false);
    // a -> b -> remote, which the graph does not have.
    let a = plugin("a", "", &hard_plugin("b"));
    let b = plugin("b", "", &hard_plugin("remote"));
    let mut graph = Graph::new("test plugins");
    graph.add(project_node(&a));
    graph.add(project_node(&b));
    let found = graph
        .off_lines(View::of(&index), false, |_| true)
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        found.contains("plugin a is not available: needs plugin b"),
        "{found}"
    );
}

/// [`source`] with the vendor without features `extras` (plugins
/// `extras-check` and `extras-hook`, whose vendor.toml has `requires`),
/// which lunar-acme's vendor.toml names with `acme_dep` (`features =
/// false` entries) on top of its own.
fn with_extras(acme_dep: &str, requires: &str) -> VendorIndex {
    let mut index = source(false);
    let acme = &mut index.vendors[1];
    acme.manifest = VendorManifest::parse(&format!(
        "schema = 1\nid = \"lunar-acme\"\nname = \"a\"\nnamespace = \"oems/acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\", {{ id = \"lunar-beta\", namespace = \"oems/beta\", optional = true }}{acme_dep}]\nplugins = [\"oems/acme/acme-hook\", \"oems/acme/acme-check\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
    ))
    .unwrap();
    let manifest = VendorManifest::parse(&format!(
        "schema = 1\nid = \"extras\"\nname = \"Extras\"\nvisibility = \"public\"\n{requires}plugins = [\"tools/extras-check\", \"tools/extras-hook\"]\n\n[license]\nspdx = \"Apache-2.0\"\n"
    ))
    .unwrap();
    index
        .featureless
        .push(crate::build::vendor_graph::FeaturelessVendor {
            id: "extras".to_string(),
            url: "https://example.com/extras.git".to_string(),
            commit: "1".repeat(40),
            manifest,
            plugins: Vec::new(),
            absent: vec![AbsentVendor {
                id: "lunar-gamma".to_string(),
                namespace: "oems/acme/gamma".to_string(),
                declared_by: vec!["extras".to_string()],
            }],
        });
    index
}

#[test]
fn plugins_of_a_vendor_without_features_are_named_through_its_requirers() {
    let index = with_extras(
        ", { id = \"extras\", features = false }",
        "requires = [\"lunar\"]\n",
    );
    let acme = plugin("acme-check", "", &hard_plugin("extras-check"));
    let core = plugin("core-check", "", &optional_plugin("extras-check"));
    let extras = plugin(
        "extras-check",
        "",
        &format!(
            "{}{}{}",
            hard_plugin("extras-hook"),
            hard_plugin("core-check"),
            optional_plugin("acme-check")
        ),
    );
    let hook = plugin("extras-hook", HOOKS, "");
    let declared = [
        Declared {
            vendor: "lunar-acme",
            manifest: &acme,
        },
        Declared {
            vendor: "lunar",
            manifest: &core,
        },
        Declared {
            vendor: "extras",
            manifest: &extras,
        },
        Declared {
            vendor: "extras",
            manifest: &hook,
        },
    ];
    let found = messages(&declaration_problems(&index, &declared));
    // The member that requires it names its plugins; lunar does not.
    assert!(!found.contains("lunar-acme/acme-check"), "{found}");
    assert!(found.contains("lunar/core-check: requires plugin extras-check of vendor extras, which vendor lunar does not require"), "{found}");
    // Its own plugins and those of the vendors it requires, not of others.
    assert!(found.contains("extras/extras-check: requires plugin acme-check of vendor lunar-acme, which vendor extras does not require"), "{found}");
    assert!(!found.contains("plugin extras-hook"), "{found}");
    assert!(!found.contains("plugin core-check of"), "{found}");
    // The judgement finds the plugin of the vendor without features.
    let mut graph = Graph::new("the vendors' plugins");
    graph.add(vendor_node(&acme, "lunar-acme"));
    graph.add(Node::of_manifest(
        &extras,
        "vendor:extras".to_string(),
        Some("extras".to_string()),
        None,
    ));
    graph.add(Node::of_manifest(
        &hook,
        "vendor:extras".to_string(),
        Some("extras".to_string()),
        None,
    ));
    graph.add(vendor_node(&core, "lunar"));
    let judged = graph.judge("acme-check", View::of(&index));
    assert_eq!(judged[0].met, Some(true), "{judged:?}");
    assert_eq!(judged[0].from.as_deref(), Some("vendor:extras"));
}

#[test]
fn an_absent_optional_vendor_without_features_turns_its_plugins_off() {
    let index = with_extras(", { id = \"gone\", features = false, optional = true }", "");
    let acme = plugin("acme-check", "", &optional_plugin("gone-check"));
    let declared = [Declared {
        vendor: "lunar-acme",
        manifest: &acme,
    }];
    assert_eq!(messages(&declaration_problems(&index, &declared)), "");
    let mut graph = Graph::new("the vendors' plugins");
    graph.add(vendor_node(&acme, "lunar-acme"));
    let lines = graph.off_lines(View::of(&index), false, |_| true);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].1.contains("is off: needs plugin gone-check"),
        "{lines:?}"
    );
    assert!(
        lines[0]
            .1
            .contains("(vendor gone, lunar-beta are not loaded)"),
        "{lines:?}"
    );
    // A plugin that manages the build needs it at every build.
    let hook = plugin("acme-hook", HOOKS, &hard_plugin("gone-check"));
    let found = messages(&declaration_problems(
        &index,
        &[Declared {
            vendor: "lunar-acme",
            manifest: &hook,
        }],
    ));
    assert!(found.contains("requires plugin gone-check, which neither vendor lunar-acme nor a vendor it requires declares"), "{found}");
}

#[test]
fn feature_entries_of_a_vendor_without_features_see_its_absent_vendors() {
    let index = with_extras(
        ", { id = \"extras\", features = false }",
        "requires = [\"lunar-acme\", { id = \"lunar-gamma\", namespace = \"oems/acme/gamma\", optional = true }]\n",
    );
    let extras = plugin(
        "extras-check",
        "",
        &format!(
            "{}{}",
            optional_feature("oems/acme/gamma/z"),
            optional_feature("oems/acme/nope")
        ),
    );
    let found = messages(&declaration_problems(
        &index,
        &[Declared {
            vendor: "extras",
            manifest: &extras,
        }],
    ));
    // Its absent vendor's longer namespace wins over the loaded member:
    // a legal absence. Below the member alone, the feature is unknown.
    assert!(!found.contains("gamma"), "{found}");
    assert!(
        found.contains(
            "requires feature oems/acme/nope, which is not a feature of the vendor source"
        ),
        "{found}"
    );
    let node = Node::of_manifest(
        &extras,
        "vendor:extras".to_string(),
        Some("extras".to_string()),
        None,
    );
    let mut graph = Graph::new("the vendors' plugins");
    graph.add(node);
    let judged = graph.judge("extras-check", View::of(&index));
    assert_eq!(judged[0].met, Some(false));
    assert!(
        judged[0]
            .why
            .as_deref()
            .is_some_and(|why| why.contains("vendor lunar-gamma is not loaded")),
        "{judged:?}"
    );
    // A plugin of the lunar repository does not see that vendor.
    let acme = plugin("acme-check", "", &optional_feature("oems/acme/gamma/z"));
    let found = messages(&declaration_problems(
        &index,
        &[Declared {
            vendor: "lunar-acme",
            manifest: &acme,
        }],
    ));
    assert!(
        found.contains(
            "requires feature oems/acme/gamma/z, which is not a feature of the vendor source"
        ),
        "{found}"
    );
}
