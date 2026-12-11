// SPDX-License-Identifier: Apache-2.0
use super::*;

fn files(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

fn roots(spec: &BuildSpec) -> Vec<(String, bool)> {
    rust_roots(spec)
        .into_iter()
        .map(|root| (root.path, root.glue))
        .collect()
}

#[test]
fn the_roots_are_the_rust_sources_of_the_objects_once_each_in_object_order() {
    let build = r#"
        [[object]]
        name = "first"
        sources = ["b/main.rs", "shared.rs"]
        when = "enable"
        [[object]]
        name = "second"
        sources = ["a/main.rs", "x.c"]
        when = "enable"
        glue = true
        [[object]]
        name = "third"
        sources = ["shared.rs"]
        when = "enable"
    "#;
    let paths = files(&["a/main.rs", "b/main.rs", "shared.rs", "x.c"]);
    let spec = unit_spec("core/x", &paths, Some(build)).unwrap();
    assert_eq!(
        roots(&spec),
        [
            ("b/main.rs".to_string(), false),
            ("shared.rs".to_string(), false),
            ("a/main.rs".to_string(), true),
        ]
    );
}

#[test]
fn a_contributor_s_rust_entry_gives_its_root_with_the_entry_s_glue() {
    let build = r#"
        contribute = [
          { host = "core/host", object = "host", sources = ["hook.c"], when = "enable" },
          { host = "core/host", object = "host", glue = true, sources = ["main.rs"], when = "enable" },
        ]
    "#;
    let paths = files(&["hook.c", "main.rs", "util.rs"]);
    let spec = unit_spec("oems/x/qos", &paths, Some(build)).unwrap();
    assert!(spec.object.is_empty(), "a contributor builds no object");
    assert_eq!(roots(&spec), [("main.rs".to_string(), true)]);
    let plain = build.replace("glue = true, ", "");
    let spec = unit_spec("oems/x/qos", &paths, Some(&plain)).unwrap();
    assert_eq!(roots(&spec), [("main.rs".to_string(), false)]);
}

#[test]
fn derived_objects_give_their_roots_and_a_build_toml_that_does_not_parse_none() {
    let paths = files(&["main.rs", "util.rs", "y.c"]);
    let spec = unit_spec("core/x", &paths, None).unwrap();
    assert_eq!(roots(&spec), [("main.rs".to_string(), false)]);
    assert!(unit_spec("core/x", &paths, Some("[[object]\n")).is_none());
}

#[test]
fn the_empty_facts_list_every_file_and_root_their_kind_lists() {
    let unit = ScanUnit {
        id: "core/x".to_string(),
        files: files(&[".git/x.rs", "a.c", "b.rs", "c.h", "gone.rs"]),
        unread: files(&["gone.rs"]),
        rust_roots: vec![
            ScanRoot {
                path: "b.rs".to_string(),
                glue: false,
            },
            ScanRoot {
                path: "g.rs".to_string(),
                glue: true,
            },
        ],
        ..ScanUnit::default()
    };
    let facts = empty_facts(&unit);
    assert!(problems(&facts, &unit).is_empty());
    let Some(Fact::Complete { value }) = &facts.imports else {
        panic!("imports");
    };
    let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(listed, [".git/x.rs", "b.rs"]);
    let Some(Fact::Complete { value }) = &facts.glue else {
        panic!("glue");
    };
    let listed: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
    assert_eq!(listed, ["g.rs"]);
    // Each kind of the plugin's own reading is there; the source check
    // kinds are not.
    let missing = facts.missing();
    assert_eq!(missing.len(), 7, "{missing:?}");
    assert!(missing.iter().all(|kind| !OWN_READ_KINDS.contains(kind)));
}

#[test]
fn a_crate_root_comes_first_in_what_it_reaches_and_one_not_read_reaches_nothing() {
    let root = |path: &str| ScanRoot {
        path: path.to_string(),
        glue: false,
    };
    let unit = ScanUnit {
        id: "core/x".to_string(),
        files: files(&["gone.rs", "main.rs", "patches/p.rs", "util.rs"]),
        unread: files(&["gone.rs"]),
        rust_roots: vec![
            root("main.rs"),
            root("gone.rs"),
            root("absent.rs"),
            root("patches/p.rs"),
        ],
        ..ScanUnit::default()
    };
    let base = empty_facts(&unit);
    assert!(problems(&base, &unit).is_empty());
    // (the root, what it reaches, why that is bad)
    let cases = [
        (
            "main.rs",
            vec![],
            "main.rs reaches nothing, not even itself",
        ),
        (
            "main.rs",
            vec!["util.rs", "main.rs"],
            "main.rs reaches util.rs before itself",
        ),
        (
            "gone.rs",
            vec!["gone.rs"],
            "gone.rs is not a copied .rs file outside patches/ that was read, but it reaches gone.rs",
        ),
        (
            "absent.rs",
            vec!["util.rs"],
            "absent.rs is not a copied .rs file outside patches/ that was read, but it reaches util.rs",
        ),
        (
            "patches/p.rs",
            vec!["patches/p.rs"],
            "patches/p.rs is not a copied .rs file outside patches/ that was read, but it reaches patches/p.rs",
        ),
    ];
    for (name, reached, why) in cases {
        let mut facts = base.clone();
        let Some(Fact::Complete { value }) = &mut facts.crates else {
            panic!("crates");
        };
        let found = value.roots.iter_mut().find(|r| r.root == name).unwrap();
        found.files = files(&reached);
        assert_eq!(
            problems(&facts, &unit),
            [("crates", why.to_string())],
            "{name}"
        );
    }
}
