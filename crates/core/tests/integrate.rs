// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::feature::{self, HookPoint, Macros, Menu, TopLevel};
use lunar_core::build::generate::{Generator, Scope};
use lunar_core::build::index::VendorIndex;
use lunar_core::build::manifest::manifest::RustRuntime;
use lunar_core::build::resolve_features;
use lunar_core::build::rust_runtime::Runtime;
use lunar_core::build::staged::StagedView;
use lunar_core::build::vendor::{self, VendorInput};
use lunar_core::config::{FeatureMode, FeatureRef, Flavor, Profile, Project};
use lunar_core::infra::home::Home;
use lunar_core::kmi::pins::Pins;

mod support;

const BRANCHES: [&str; 6] = [
    "android12-5.10",
    "android13-5.15",
    "android14-6.1",
    "android15-6.6",
    "android16-6.12",
    "android17-6.18",
];

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("integrate-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn top_dir(branch: &str) -> PathBuf {
    workspace().join("tests/fixtures").join(branch).join("top")
}

fn read_top(branch: &str) -> TopLevel {
    let dir = top_dir(branch);
    TopLevel {
        kbuild: fs::read_to_string(dir.join("Kbuild")).ok(),
        makefile: fs::read_to_string(dir.join("Makefile")).unwrap(),
        kconfig: fs::read_to_string(dir.join("Kconfig")).unwrap(),
    }
}

/// The Rust runtime that a build of the fixtures has: `rust/lunar` of
/// lunar's vendor tree. The fixture trees leave its declaration out, which
/// would make their index wait for a scan of the sources.
fn lunar_runtime() -> Runtime {
    Runtime {
        feature: "rust/lunar".to_string(),
        vendor: "lunar".to_string(),
        declared: RustRuntime {
            plugin: "lunar-rust".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
            ctypes_prefix: "::lunar::ffi".to_string(),
            legacy_lookup: "lunar_symbol_get_legacy".to_string(),
            ext_feature: "core/ext".to_string(),
            ext_layout: "core/ext_layout.rs".to_string(),
        },
    }
}

/// What the fixtures stage with: the runtime `runtime`, every feature in
/// its scope, and the plugin's recorded answers.
fn generator(runtime: &Runtime) -> Generator<'_> {
    Generator {
        runtime: Some(runtime),
        scope: Scope::All("lunar"),
        source: Some(&support::RecordedGenerate),
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn hook_in_point_of_every_ack_branch() {
    let expected: [(&str, HookPoint); 6] = [
        ("android12-5.10", HookPoint::Makefile(1267)),
        ("android13-5.15", HookPoint::Makefile(1242)),
        ("android14-6.1", HookPoint::Kbuild(100)),
        ("android15-6.6", HookPoint::Kbuild(100)),
        ("android16-6.12", HookPoint::Kbuild(100)),
        ("android17-6.18", HookPoint::Kbuild(112)),
    ];
    assert_eq!(expected.clone().map(|(b, _)| b), BRANCHES);
    for (branch, point) in expected {
        let top = read_top(branch);
        let hooked = feature::hook_top_level(&top).unwrap_or_else(|err| panic!("{branch}: {err}"));
        assert_eq!(hooked.point, point, "{branch}");
        assert!(
            hooked
                .kconfig
                .starts_with(top.kconfig.trim_end_matches('\n')),
            "{branch}"
        );
        assert!(
            hooked.kconfig.ends_with("\nsource \"lunar/Kconfig\"\n"),
            "{branch}"
        );
        match point {
            HookPoint::Kbuild(line) => {
                let text = hooked.kbuild.unwrap();
                let lines: Vec<&str> = text.lines().collect();
                assert_eq!(lines.len(), line, "{branch}");
                assert_eq!(lines[line - 1], "obj-y\t\t\t+= lunar/", "{branch}");
                assert_eq!(
                    &lines[..line - 1],
                    top.kbuild.unwrap().lines().collect::<Vec<_>>()
                );
                assert_eq!(hooked.makefile, top.makefile, "{branch}");
            }
            HookPoint::Makefile(line) => {
                let lines: Vec<&str> = hooked.makefile.lines().collect();
                assert_eq!(lines[line - 1], "core-y\t\t+= lunar/", "{branch}");
                assert!(
                    lines[line - 2].starts_with("core-y")
                        && lines[line - 2].contains("kernel/ certs/ mm/"),
                    "{branch}: {}",
                    lines[line - 2]
                );
                assert_eq!(lines.len(), top.makefile.lines().count() + 1, "{branch}");
                assert_eq!(hooked.kbuild, top.kbuild, "{branch}");
            }
        }
    }
}

fn vendor_dir(case: &Path) -> PathBuf {
    let dir = case.join("vendor");
    write(
        &dir.join("lunar_hooks/manifest.toml"),
        "name = \"lunar_hooks\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n[integrate.headers]\n\"include/trace/hooks/lunar.h\" = \"include/lunar.h\"\n",
    );
    write(&dir.join("lunar_hooks/config.toml"), "[enable]\n");
    write(&dir.join("lunar_hooks/build.toml"), "");
    write(
        &dir.join("lunar_hooks/README.md"),
        "# Lunar hooks\n\nProvide vendor hooks.\n",
    );
    write(&dir.join("lunar_hooks/lunar_hooks.c"), "int x;\n");
    write(
        &dir.join("lunar_hooks/include/lunar.h"),
        "#define LUNAR_HOOKS_API 1\n",
    );
    write(
        &dir.join("lunar_info/manifest.toml"),
        "name = \"lunar_info\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[relations]\nrequires = [\"lunar_hooks\"]\n[preset]\nenable = true\n",
    );
    write(&dir.join("lunar_info/config.toml"), "[enable]\n");
    write(&dir.join("lunar_info/build.toml"), "");
    write(
        &dir.join("lunar_info/README.md"),
        "# Lunar information\n\nReport the kernel version.\n",
    );
    write(
        &dir.join("lunar_info/lunar_info.c"),
        "const char *v = LUNAR_PRODUCT_VERSION;\n",
    );
    write(
        &dir.join("lunar_info/patches/android14-6.1/0001-touch.patch"),
        "--- a/touched.txt\n+++ b/touched.txt\n@@ -1 +1,2 @@\n line\n+added\n",
    );
    dir
}

fn refs() -> Vec<FeatureRef> {
    ["lunar_hooks", "lunar_info"]
        .iter()
        .map(|name| FeatureRef {
            name: name.to_string(),
            mode: FeatureMode::Builtin,
        })
        .collect()
}

fn project() -> Project {
    Project::load(&fixture_project()).unwrap()
}

#[test]
fn integration_into_a_tree_of_every_branch() {
    let project = project();
    for branch in BRANCHES {
        let case = tmp(&format!("tree-{branch}"));
        let vendor = vendor_dir(&case);
        let src = case.join("src");
        for file in ["Kconfig", "Makefile"] {
            write(
                &src.join(file),
                &fs::read_to_string(top_dir(branch).join(file)).unwrap(),
            );
        }
        if let Ok(kbuild) = fs::read_to_string(top_dir(branch).join("Kbuild")) {
            write(&src.join("Kbuild"), &kbuild);
        }
        let source = &project.sources[branch];
        let specs = feature::load_specs(&vendor, &refs()).unwrap();
        let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
        let macros = Macros::new(source, Flavor::Gki, Some(1), "2026.10.1").unwrap();
        let record = feature::integrate(
            &src,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Menu::new("Demo \"Kernel\""),
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .unwrap();
        assert_eq!(record.features, ["lunar_hooks", "lunar_info"]);
        assert_eq!(record.headers, ["include/trace/hooks/lunar.h"]);

        for name in ["lunar_hooks", "lunar_info"] {
            assert!(src.join("lunar").join(name).join("Kconfig").is_file());
            for omitted in ["manifest.toml", "config.toml", "build.toml", "patches"] {
                assert!(!src.join("lunar").join(name).join(omitted).exists());
            }
        }
        assert!(src.join("lunar/lunar_hooks/lunar_hooks.c").is_file());
        assert!(src.join("lunar/lunar_info/Kbuild").is_file());
        assert_eq!(
            fs::read_to_string(src.join("include/trace/hooks/lunar.h")).unwrap(),
            "#define LUNAR_HOOKS_API 1\n"
        );
        let makefile = fs::read_to_string(src.join("lunar/Makefile")).unwrap();
        assert!(makefile.contains(&format!(
            "-DLUNAR_ANDROID_VERSION={}",
            branch
                .trim_start_matches("android")
                .split('-')
                .next()
                .unwrap()
        )));
        assert!(makefile.ends_with("obj-y += lunar_hooks/\nobj-y += lunar_info/\n"));
        // Only the feature that names the version macro gets it.
        assert!(!makefile.contains("LUNAR_PRODUCT_VERSION"), "{makefile}");
        assert_eq!(
            fs::read_to_string(src.join("lunar/lunar_info/Kbuild")).unwrap(),
            concat!(
                "# SPDX-License-Identifier: GPL-2.0\n",
                "# @generated by lunar. Do not edit; run \"lunar build\" to regenerate.\n",
                "obj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\n",
                "subdir-ccflags-y += -DLUNAR_PRODUCT_VERSION=\\\"2026.10.1\\\"\n",
            )
        );
        assert!(
            !fs::read_to_string(src.join("lunar/lunar_hooks/Kbuild"))
                .unwrap()
                .contains("LUNAR_PRODUCT_VERSION")
        );
        let kconfig = fs::read_to_string(src.join("lunar/Kconfig")).unwrap();
        assert!(kconfig.contains("source \"lunar/lunar_info/Kconfig\""));
        // The menu takes the title the build passes (the root vendor's name), escaped.
        assert!(
            kconfig.contains("\nmenu \"Demo \\\"Kernel\\\"\"\n"),
            "{kconfig}"
        );
        assert!(
            fs::read_to_string(src.join("Kconfig"))
                .unwrap()
                .ends_with("\nsource \"lunar/Kconfig\"\n")
        );
        match record.hook.unwrap() {
            HookPoint::Kbuild(_) => {
                assert!(
                    fs::read_to_string(src.join("Kbuild"))
                        .unwrap()
                        .ends_with("\nobj-y\t\t\t+= lunar/\n")
                );
                assert_eq!(
                    fs::read_to_string(src.join("Makefile")).unwrap(),
                    fs::read_to_string(top_dir(branch).join("Makefile")).unwrap()
                );
            }
            HookPoint::Makefile(_) => {
                assert!(
                    fs::read_to_string(src.join("Makefile"))
                        .unwrap()
                        .contains("\ncore-y\t\t+= lunar/\n")
                );
                assert!(
                    !src.join("Kbuild").exists()
                        || !fs::read_to_string(src.join("Kbuild"))
                            .unwrap()
                            .contains("lunar/")
                );
            }
        }
    }
}

#[test]
fn module_features_are_staged_with_a_generated_kbuild() {
    let project = project();
    let case = tmp("modules");
    let vendor = vendor_dir(&case);
    let source = &project.sources["android14-6.1"];
    let refs = vec![
        FeatureRef {
            name: "lunar_hooks".to_string(),
            mode: FeatureMode::Builtin,
        },
        FeatureRef {
            name: "lunar_info".to_string(),
            mode: FeatureMode::Module,
        },
    ];
    let specs = feature::load_specs(&vendor, &refs).unwrap();
    let planned = feature::plan(&refs, &specs, source, "p").unwrap();
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();

    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let record = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(record.features, ["lunar_hooks"]);
    assert!(!src.join("lunar/lunar_info").exists());
    assert!(
        !fs::read_to_string(src.join("lunar/Kconfig"))
            .unwrap()
            .contains("lunar_info")
    );
    assert!(
        !fs::read_to_string(src.join("lunar/Makefile"))
            .unwrap()
            .contains("lunar_info")
    );
    assert!(
        feature::config_fragment(&planned, &[]).unwrap().text == "CONFIG_LUNAR_LUNAR_HOOKS=y\n"
    );

    let mod_dir = case.join("mod");
    let staged = feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].name, "lunar_info");
    assert_eq!(staged[0].config, ["CONFIG_LUNAR_LUNAR_INFO=m"]);
    let dir = mod_dir.join("lunar_info");
    assert!(dir.join("lunar_info.c").is_file());
    for omitted in ["manifest.toml", "config.toml", "build.toml", "patches"] {
        assert!(!dir.join(omitted).exists());
    }
    let kbuild = fs::read_to_string(dir.join("Kbuild")).unwrap();
    assert!(kbuild.contains("\nccflags-y += -DLUNAR_ANDROID_VERSION=14 "));
    assert!(
        kbuild.contains(" -DLUNAR_PRODUCT_VERSION=\\\"2026.10.1\\\"\n"),
        "{kbuild}"
    );
    assert!(kbuild.ends_with("obj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\n"));
    assert!(!dir.join("Kbuild.feature").exists());
    assert!(
        feature::stage_modules(
            &mod_dir,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Pins::default(),
            &generator(&lunar_runtime())
        )
        .unwrap_err()
        .to_string()
        .contains("already exists")
    );
    // A module whose sources never name the version compiles without it.
    write(
        &vendor.join("lunar_info/lunar_info.c"),
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    let mod_dir = case.join("mod-unversioned");
    feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    let kbuild = fs::read_to_string(mod_dir.join("lunar_info/Kbuild")).unwrap();
    assert!(!kbuild.contains("LUNAR_PRODUCT_VERSION"), "{kbuild}");
}

#[test]
fn mixed_rust_modules_keep_all_staged_sources_unchanged_with_modinfo_enabled() {
    let case = tmp("rust-modinfo");
    let vendor = case.join("vendor");
    let id = "tests/rust/platform";
    let dir = vendor.join(id);
    fs::create_dir_all(&dir).unwrap();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/tests-rust-platform");
    for name in ["manifest.toml", "config.toml", "README.md"] {
        fs::copy(golden.join(name), dir.join(name)).unwrap();
    }
    let manifest = dir.join("manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        text.replace("[license]\nspdx = \"GPL-2.0\"\n\n", ""),
    )
    .unwrap();
    // The vendor layout: the Rust root is main.rs and the C source has no lunar_ prefix.
    let build = fs::read_to_string(golden.join("build.toml"))
        .unwrap()
        .replace("lunar_platform_main.rs", "main.rs")
        .replace("lunar_platform_soft.c", "soft.c");
    fs::write(dir.join("build.toml"), build).unwrap();
    // Each source with the name it is staged under.
    let sources = [
        (
            "main.rs",
            "lunar_platform_main.rs",
            "// SPDX-License-Identifier: GPL-2.0\nmod child;\n",
        ),
        (
            "soft.c",
            "soft.c",
            "// SPDX-License-Identifier: GPL-2.0\nMODULE_LICENSE(\"GPL\");\n",
        ),
        (
            "child.rs",
            "child.rs",
            "// SPDX-License-Identifier: GPL-2.0\n",
        ),
    ];
    for (name, _, text) in sources {
        write(&dir.join(name), text);
    }
    let spec = feature::load_v2(
        &dir,
        id,
        true,
        lunar_core::build::manifest::Vendors::OnDisk {
            runtime: Some(&lunar_runtime()),
        },
        &Default::default(),
    )
    .unwrap();
    let planned = [feature::PlannedFeature {
        spec,
        mode: FeatureMode::Module,
        layer_config: false,
    }];
    let project = project();
    let macros = Macros::new(
        &project.sources["android16-6.12"],
        Flavor::Gki,
        None,
        "2026.11.1",
    )
    .unwrap();
    let staged = feature::stage_modules(
        &case.join("mod"),
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(staged[0].config, ["CONFIG_LUNAR_TESTS_RUST_PLATFORM=m"]);
    for (name, staged_name, text) in sources {
        assert_eq!(
            fs::read_to_string(staged[0].dir.join(staged_name)).unwrap(),
            text
        );
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), text);
    }
    for name in [
        "main.rs",
        "manifest.toml",
        "config.toml",
        "build.toml",
        "Makefile",
        "Kconfig",
    ] {
        assert!(!staged[0].dir.join(name).exists());
    }
    let kbuild = fs::read_to_string(staged[0].dir.join("Kbuild")).unwrap();
    assert!(kbuild.contains("rustflags-y += --extern lunar --extern lunar_core\nobj-$(CONFIG_LUNAR_TESTS_RUST_PLATFORM) += lunar_platform.o\nlunar_platform-y := lunar_platform_main.o soft.o\n"), "{kbuild}");
}

fn files_below(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// The generated lunar/Kconfig, lunar/Makefile, the staged tree and the
/// staged module directory of one-level IDs, byte for byte.
#[test]
fn generation_output_for_one_level_ids() {
    let project = project();
    let case = tmp("one-level-bytes");
    let vendor = vendor_dir(&case);
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    for id in ["lunar_hooks", "lunar_info"] {
        assert_eq!(feature::tree_dir(id), id);
    }
    let header = "# SPDX-License-Identifier: GPL-2.0\n# @generated by lunar. Do not edit; run \"lunar build\" to regenerate.\n";
    // Only lunar_info names LUNAR_PRODUCT_VERSION and gets its flag.
    let ccflags = "-DLUNAR_ANDROID_VERSION=14 -DLUNAR_KMI_GENERATION=11 -DLUNAR_OGKI=0 -DLUNAR_SOURCE_ID=\\\"android14-6.1\\\"";
    let version = "-DLUNAR_PRODUCT_VERSION=\\\"2026.10.1\\\"";
    let kconfig = format!(
        "{header}\nmenu \"LunarKernel\"\n\nsource \"lunar/lunar_hooks/Kconfig\"\nsource \"lunar/lunar_info/Kconfig\"\n\nendmenu\n"
    );
    let makefile = format!(
        "{header}\nsubdir-ccflags-y += {ccflags}\n\nobj-y += lunar_hooks/\nobj-y += lunar_info/\n"
    );
    assert_eq!(
        feature::generate_kconfig(&Menu::new("LunarKernel"), &["lunar_hooks", "lunar_info"]),
        kconfig
    );
    assert_eq!(
        feature::generate_makefile(&["lunar_hooks", "lunar_info"], &macros),
        makefile
    );

    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let specs = feature::load_specs(&vendor, &refs()).unwrap();
    let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
    feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(
        files_below(&src.join("lunar")),
        [
            "Kconfig",
            "Makefile",
            "lunar_hooks/Kbuild",
            "lunar_hooks/Kconfig",
            "lunar_hooks/include/lunar.h",
            "lunar_hooks/lunar_hooks.c",
            "lunar_info/Kbuild",
            "lunar_info/Kconfig",
            "lunar_info/lunar_info.c",
        ]
    );
    assert_eq!(
        fs::read_to_string(src.join("lunar/Kconfig")).unwrap(),
        kconfig
    );
    assert_eq!(
        fs::read_to_string(src.join("lunar/Makefile")).unwrap(),
        makefile
    );
    assert_eq!(
        fs::read_to_string(src.join("lunar/lunar_info/Kbuild")).unwrap(),
        format!(
            "{header}obj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\nsubdir-ccflags-y += {version}\n"
        )
    );

    let module_refs = vec![FeatureRef {
        name: "lunar_info".to_string(),
        mode: FeatureMode::Module,
    }];
    let mut module_specs = specs.clone();
    module_specs.get_mut("lunar_info").unwrap().requires.clear();
    let planned = feature::plan(&module_refs, &module_specs, source, "p").unwrap();
    let mod_dir = case.join("mod");
    let staged = feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(staged[0].dir, mod_dir.join("lunar_info"));
    assert_eq!(
        files_below(&mod_dir),
        ["lunar_info/Kbuild", "lunar_info/lunar_info.c"]
    );
    assert_eq!(
        fs::read_to_string(mod_dir.join("lunar_info/Kbuild")).unwrap(),
        format!(
            "{header}ccflags-y += {ccflags} {version}\nobj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\n"
        )
    );
}

/// Every file below `root` with its bytes.
fn contents_below(root: &Path) -> Vec<(String, Vec<u8>)> {
    files_below(root)
        .into_iter()
        .map(|file| {
            let bytes = fs::read(root.join(&file)).unwrap();
            (file, bytes)
        })
        .collect()
}

/// The fixture vendor tree after the move: lunar_hooks and lunar_info at
/// their nested IDs, listing the old names as aliases.
fn moved_vendor_dir(case: &Path) -> PathBuf {
    let old = vendor_dir(&case.join("old"));
    let dir = case.join("vendor");
    for (id, name) in [("core/hooks", "lunar_hooks"), ("core/info", "lunar_info")] {
        for file in files_below(&old.join(name)) {
            let text = fs::read_to_string(old.join(name).join(&file)).unwrap();
            let text = if file == "manifest.toml" {
                text.replace(
                    &format!("name = \"{name}\"\n"),
                    &format!("name = \"{name}\"\naliases = [\"{name}\"]\n"),
                )
                .replace(
                    "requires = [\"lunar_hooks\"]",
                    "requires = [\"core/hooks\"]",
                )
            } else if file == "build.toml" {
                // The object keeps the old directory's name, which the new
                // directory no longer derives.
                format!(
                    "object = [{{ name = \"{name}\", sources = [\"{name}.c\"], when = \"enable\" }}]\n"
                )
            } else {
                text
            };
            write(&dir.join(id).join(&file), &text);
        }
    }
    // This fixture keeps its hooks documentation in the feature directory. Documentation
    // is not copied into the kernel tree.
    write(
        &dir.join("core/hooks/README.md"),
        "# Lunar hooks\n\nProvide vendor hooks.\n",
    );
    write(&dir.join("core/hooks/README.zh-CN.md"), "# lunar hooks\n");
    dir
}

/// A feature with a nested ID is staged under its ID: the staged tree and
/// the module directory are those of the one-level layout with the old
/// directory names replaced by the IDs, and nothing else differs.
#[test]
fn nested_ids_are_staged_under_their_id() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    assert_eq!(feature::tree_dir("core/info"), "core/info");

    let stage = |case: &Path, vendor: &Path, hooks: &str, info: &str| {
        let src = case.join("src");
        for file in ["Kconfig", "Makefile", "Kbuild"] {
            write(
                &src.join(file),
                &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
            );
        }
        let refs: Vec<FeatureRef> = [hooks, info]
            .iter()
            .map(|name| FeatureRef {
                name: name.to_string(),
                mode: FeatureMode::Builtin,
            })
            .collect();
        let specs = feature::load_specs(vendor, &refs).unwrap();
        let planned = feature::plan(&refs, &specs, source, "p").unwrap();
        let record = feature::integrate(
            &src,
            &StagedView::single(vendor, Vec::new()),
            &planned,
            &macros,
            &Menu::new("LunarKernel"),
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .unwrap();
        let module_refs = vec![FeatureRef {
            name: info.to_string(),
            mode: FeatureMode::Module,
        }];
        let mut module_specs = specs.clone();
        module_specs.get_mut(info).unwrap().requires.clear();
        let planned = feature::plan(&module_refs, &module_specs, source, "p").unwrap();
        let mod_dir = case.join("mod");
        let staged = feature::stage_modules(
            &mod_dir,
            &StagedView::single(vendor, Vec::new()),
            &planned,
            &macros,
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .unwrap();
        assert_eq!(staged[0].name, info);
        assert_eq!(staged[0].dir, mod_dir.join(info));
        (
            record.features,
            contents_below(&src),
            contents_below(&mod_dir),
        )
    };

    let old_case = tmp("moved-old");
    let old_vendor = vendor_dir(&old_case);
    let (old_features, old_tree, old_mod) =
        stage(&old_case, &old_vendor, "lunar_hooks", "lunar_info");
    let new_case = tmp("moved-new");
    let new_vendor = moved_vendor_dir(&new_case);
    let (new_features, new_tree, new_mod) =
        stage(&new_case, &new_vendor, "core/hooks", "core/info");

    assert_eq!(old_features, ["lunar_hooks", "lunar_info"]);
    assert_eq!(new_features, ["core/hooks", "core/info"]);
    assert!(
        old_tree
            .iter()
            .any(|(f, _)| f == "lunar/lunar_info/lunar_info.c")
    );
    assert!(
        old_tree
            .iter()
            .any(|(f, _)| f == "include/trace/hooks/lunar.h")
    );
    let renamed = |files: Vec<(String, Vec<u8>)>| -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = files
            .into_iter()
            .map(|(file, bytes)| {
                let rename = |text: &str| {
                    text.replace("lunar_hooks/", "core/hooks/")
                        .replace("lunar_info/", "core/info/")
                };
                let bytes = if file.starts_with("lunar/K") || file.starts_with("lunar/M") {
                    rename(&String::from_utf8(bytes).unwrap()).into_bytes()
                } else {
                    bytes
                };
                // The Kconfig symbols are derived from the IDs, so they move too.
                let bytes = match String::from_utf8(bytes) {
                    Ok(text) => text
                        .replace("LUNAR_LUNAR_HOOKS", "LUNAR_CORE_HOOKS")
                        .replace("LUNAR_LUNAR_INFO", "LUNAR_CORE_INFO")
                        .into_bytes(),
                    Err(err) => err.into_bytes(),
                };
                let file = if file.starts_with("lunar_info/") {
                    file.replacen("lunar_info/", "core/info/", 1)
                } else {
                    rename(&file)
                };
                (file, bytes)
            })
            .collect();
        files.sort();
        files
    };
    assert!(
        new_tree
            .iter()
            .any(|(f, _)| f == "lunar/core/info/lunar_info.c")
    );
    assert_eq!(new_tree, renamed(old_tree));
    assert_eq!(new_mod, renamed(old_mod));
}

#[test]
fn integration_refuses_to_overwrite_tree_files() {
    let project = project();
    let case = tmp("overwrite");
    let vendor = vendor_dir(&case);
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    write(&src.join("include/trace/hooks/lunar.h"), "// upstream\n");
    let source = &project.sources["android14-6.1"];
    let specs = feature::load_specs(&vendor, &refs()).unwrap();
    let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let err = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("already exists in the kernel tree"), "{err}");
}

#[test]
fn integration_fails_on_an_unknown_top_level_layout() {
    let project = project();
    let case = tmp("layout");
    let vendor = vendor_dir(&case);
    let src = case.join("src");
    write(&src.join("Kconfig"), "# empty\n");
    write(&src.join("Makefile"), "all:\n");
    let source = &project.sources["android14-6.1"];
    let specs = feature::load_specs(&vendor, &refs()).unwrap();
    let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let err = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("cannot find where to add lunar/"), "{err}");
}

#[test]
fn patches_apply_in_order_and_failures_name_the_patch() {
    let project = project();
    let case = tmp("patches");
    let vendor = vendor_dir(&case);
    let src = case.join("src");
    write(&src.join("touched.txt"), "line\n");
    write(
        &case.join("profile-fix.patch"),
        "--- a/touched.txt\n+++ b/touched.txt\n@@ -1,2 +1,3 @@\n line\n added\n+again\n",
    );
    let source = &project.sources["android14-6.1"];
    let specs = feature::load_specs(&vendor, &refs()).unwrap();
    let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
    let patches = feature::collect_patches(
        &planned,
        &StagedView::single(&vendor, Vec::new()),
        source,
        &["profile-fix.patch".to_string()],
        &case,
    )
    .unwrap();
    assert_eq!(patches.len(), 2);
    let tmpdir = case.join("tmp");
    fs::create_dir_all(&tmpdir).unwrap();
    let records = feature::apply_patches(&tmpdir, &src, &patches).unwrap();
    assert_eq!(
        fs::read_to_string(src.join("touched.txt")).unwrap(),
        "line\nadded\nagain\n"
    );
    assert_eq!(records[0].origin, "feature:lunar_info");
    assert_eq!(
        records[0].path,
        "lunar_info/patches/android14-6.1/0001-touch.patch"
    );
    assert_eq!(records[1].origin, "profile");
    assert_eq!(records[0].sha256.len(), 64);

    let err = format!(
        "{:#}",
        feature::apply_patches(&tmpdir, &src, &patches).unwrap_err()
    );
    assert!(
        err.contains("0001-touch.patch") && err.contains("failed to apply"),
        "{err}"
    );

    let err = feature::collect_patches(
        &planned,
        &StagedView::single(&vendor, Vec::new()),
        source,
        &["nope.patch".to_string()],
        &case,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("nope.patch"), "{err}");

    let other = &project.sources["android15-6.6"];
    assert!(
        feature::collect_patches(
            &planned,
            &StagedView::single(&vendor, Vec::new()),
            other,
            &[],
            &case
        )
        .unwrap()
        .is_empty()
    );
}

/// Use the golden core/info definition with the hooks fixture and a stale
/// handwritten Makefile that staging must omit.
fn golden_info_vendor_dir(case: &Path) -> PathBuf {
    let dir = vendor_dir(case);
    let info = dir.join("lunar_info");
    fs::remove_dir_all(&info).unwrap();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/core-info");
    for file in ["manifest.toml", "config.toml", "build.toml", "README.md"] {
        write(
            &info.join(file),
            &fs::read_to_string(golden.join(file)).unwrap(),
        );
    }
    write(&info.join("build.toml"), "");
    let manifest = info.join("manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        text.replace("[license]\nspdx = \"GPL-2.0-only\"\n\n", ""),
    )
    .unwrap();
    write(
        &info.join("lunar_info.c"),
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    write(&info.join("Makefile"), "obj-y += stale.o\n");
    write(&info.join("patches/android14-6.1/x.patch"), "");
    dir
}

#[test]
fn staging_generates_files_and_omits_handwritten_build_files() {
    let project = project();
    let case = tmp("generated-staging");
    let vendor = golden_info_vendor_dir(&case);
    let source = &project.sources["android14-6.1"];
    let refs = |mode| {
        vec![
            FeatureRef {
                name: "lunar_hooks".to_string(),
                mode: FeatureMode::Builtin,
            },
            FeatureRef {
                name: "lunar_info".to_string(),
                mode,
            },
        ]
    };
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();

    // Builtin: generated Kconfig and Kbuild, nothing of the definition.
    let builtin = refs(FeatureMode::Builtin);
    let specs = feature::load_specs(&vendor, &builtin).unwrap();
    let planned = feature::plan(&builtin, &specs, source, "p").unwrap();
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let record = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(record.features, ["lunar_hooks", "lunar_info"]);
    let staged = src.join("lunar/lunar_info");
    let mut names: Vec<String> = fs::read_dir(&staged)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["Kbuild", "Kconfig", "lunar_info.c"]);
    assert!(
        fs::read_to_string(staged.join("Kconfig"))
            .unwrap()
            .contains("config LUNAR_LUNAR_INFO\n\ttristate \"LunarKernel information in sysfs\"\n")
    );
    assert!(
        fs::read_to_string(staged.join("Kbuild"))
            .unwrap()
            .ends_with("\nobj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\n")
    );
    assert!(src.join("lunar/lunar_hooks/Kbuild").is_file());
    assert!(
        fs::read_to_string(src.join("lunar/Kconfig"))
            .unwrap()
            .contains(
                "source \"lunar/lunar_hooks/Kconfig\"\nsource \"lunar/lunar_info/Kconfig\"\n"
            )
    );
    assert_eq!(
        feature::config_fragment(&planned, &[]).unwrap().text,
        "CONFIG_LUNAR_LUNAR_HOOKS=y\nCONFIG_LUNAR_LUNAR_INFO=y\n"
    );

    // Module form: one Kbuild with the version macros, CONFIG_LUNAR_LUNAR_INFO=m.
    let module = refs(FeatureMode::Module);
    let specs = feature::load_specs(&vendor, &module).unwrap();
    let planned = feature::plan(&module, &specs, source, "p").unwrap();
    let mod_dir = case.join("mod");
    let staged = feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(staged[0].config, ["CONFIG_LUNAR_LUNAR_INFO=m"]);
    let dir = mod_dir.join("lunar_info");
    assert!(!dir.join("Makefile").exists() && !dir.join("Kconfig").exists());
    assert_eq!(
        fs::read_to_string(dir.join("Kbuild")).unwrap(),
        format!(
            "# SPDX-License-Identifier: GPL-2.0\n# @generated by lunar. Do not edit; run \"lunar build\" to regenerate.\nccflags-y += {}\nobj-$(CONFIG_LUNAR_LUNAR_INFO) += lunar_info.o\n",
            macros.ccflags()
        )
    );
    // Once a source names the version, the generated Kbuild passes it too.
    write(
        &vendor.join("lunar_info/lunar_info.c"),
        "const char *v = LUNAR_PRODUCT_VERSION;\n",
    );
    let mod_dir = case.join("mod-versioned");
    feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    let kbuild = fs::read_to_string(mod_dir.join("lunar_info/Kbuild")).unwrap();
    assert!(
        kbuild.contains(&format!(
            "ccflags-y += {} -DLUNAR_PRODUCT_VERSION=\\\"2026.10.1\\\"\n",
            macros.ccflags()
        )),
        "{kbuild}"
    );
}

#[test]
fn module_kconfig_is_opt_in_and_stages_only_configuration() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    for enabled in [false, true] {
        let case = tmp(if enabled {
            "module-kconfig"
        } else {
            "module-default"
        });
        let vendor = golden_info_vendor_dir(&case);
        let flags = vendor.join("lunar_info/build.toml");
        if enabled {
            let build = fs::read_to_string(&flags).unwrap();
            write(
                &flags,
                &format!("{build}\n[flags]\nmodule_kconfig = true\n"),
            );
        }
        let selected = vec![
            FeatureRef {
                name: "lunar_hooks".into(),
                mode: FeatureMode::Builtin,
            },
            FeatureRef {
                name: "lunar_info".into(),
                mode: FeatureMode::Module,
            },
        ];
        let specs = feature::load_specs(&vendor, &selected).unwrap();
        let planned = feature::plan(&selected, &specs, source, "p").unwrap();
        let src = case.join("src");
        for file in ["Kconfig", "Makefile", "Kbuild"] {
            fs::create_dir_all(&src).unwrap();
            fs::copy(top_dir("android14-6.1").join(file), src.join(file)).unwrap();
        }
        let record = feature::integrate(
            &src,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Menu::new("LunarKernel"),
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .unwrap();
        assert_eq!(record.features, ["lunar_hooks"]);
        let lunar = src.join("lunar");
        assert_eq!(
            fs::read_to_string(lunar.join("Kconfig"))
                .unwrap()
                .contains("source \"lunar/lunar_info/Kconfig\""),
            enabled,
        );
        assert!(
            !fs::read_to_string(lunar.join("Makefile"))
                .unwrap()
                .contains("lunar_info")
        );
        let config_only = lunar.join("lunar_info");
        if enabled {
            let files = fs::read_dir(&config_only)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_name(), "Kconfig");
        } else {
            assert!(!config_only.exists());
        }
        let staged = feature::stage_modules(
            &case.join("mod"),
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .unwrap();
        assert_eq!(staged[0].config, ["CONFIG_LUNAR_LUNAR_INFO=m"]);
        assert!(staged[0].dir.join("Kbuild").is_file());
        assert!(!staged[0].dir.join("Kconfig").exists());
    }
}

#[test]
fn shared_vendor_headers_are_installed_into_the_kernel_include_dir() {
    let project = project();
    let case = tmp("shared-headers");
    let vendor = vendor_dir(&case);
    write(&vendor.join("include/lunar/demo_stats.h"), "/* shared */\n");
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let source = &project.sources["android14-6.1"];
    let specs = feature::load_specs(&vendor, &refs()).unwrap();
    let planned = feature::plan(&refs(), &specs, source, "p").unwrap();
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let record = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert!(
        record
            .headers
            .contains(&"include/lunar/demo_stats.h".to_string())
    );
    assert_eq!(
        fs::read_to_string(src.join("include/lunar/demo_stats.h")).unwrap(),
        "/* shared */\n"
    );
    assert!(!src.join("lunar/include").exists());
}

#[test]
fn unselected_relation_headers_are_staged_installed_and_recorded_once() {
    let project = project();
    let case = tmp("relation-headers");
    let vendor = case.join("vendor");
    for (id, relations, headers) in [
        (
            "consumer",
            "[relations]\noptional = [\"optional_target\", \"selected\"]\nafter = [\"after_target\"]\n",
            &[][..],
        ),
        ("after_target", "", &["after.h", "shared.h"][..]),
        (
            "optional_target",
            "[relations]\nafter = [\"transitive\"]\n",
            &["optional.h", "selected.h", "shared.h"][..],
        ),
        ("selected", "", &["selected.h"][..]),
        ("transitive", "", &["transitive.h"][..]),
    ] {
        let dir = vendor.join(id);
        let manifest = format!(
            "name = \"{id}\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n{relations}\n"
        );
        for header in headers {
            write(
                &dir.join("include").join(header),
                &format!("/* SPDX-License-Identifier: GPL-2.0 */\n/* {id} */\n"),
            );
        }
        write(&dir.join("manifest.toml"), &manifest);
        write(&dir.join("README.md"), "# Fixture\n\nA fixture.\n");
        write(&dir.join("config.toml"), "[enable]\n");
        write(&dir.join("build.toml"), "");
        write(
            &dir.join(format!("{id}.c")),
            "// SPDX-License-Identifier: GPL-2.0\n",
        );
    }
    let profile: Profile = toml::from_str(
        "name = \"headers\"\nsource = \"android14-6.1\"\nfeatures = [\"consumer\", \"selected\"]\n",
    )
    .unwrap();
    let source = &project.sources[&profile.source];
    let home = Home::new(case.join("home"));
    let input = VendorInput::dir(vendor.clone());
    let stage = case.join("stage");
    let resolved = resolve_features(
        &profile,
        source,
        &[],
        false,
        &mut lunar_core::plugin::hook::BuildHooks::None,
        &mut || VendorIndex::from_dir(&vendor),
        &mut |index, names| vendor::stage(&project, &home, &input, index, names, &stage),
    )
    .unwrap()
    .unwrap();
    for (target, files) in [
        (
            "after_target",
            &[
                "build.toml",
                "include/after.h",
                "include/shared.h",
                "manifest.toml",
            ][..],
        ),
        (
            "optional_target",
            &[
                "build.toml",
                "config.toml",
                "include/optional.h",
                "include/selected.h",
                "include/shared.h",
                "manifest.toml",
            ][..],
        ),
    ] {
        let mut staged = files_below(&resolved.view.join(target));
        staged.sort();
        assert_eq!(staged, files);
    }
    assert!(!resolved.view.join("transitive").exists());

    let src = case.join("src");
    write(&src.join("Kconfig"), "");
    write(&src.join("Makefile"), "core-y += kernel/\n");
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let record = feature::integrate(
        &src,
        &resolved.view,
        &resolved.planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(record.features, ["selected", "consumer"]);
    assert_eq!(
        record.headers,
        [
            "include/lunar/selected.h",
            "include/lunar/after.h",
            "include/lunar/shared.h",
            "include/lunar/optional.h"
        ]
    );
    for (header, provider) in [
        ("selected.h", "selected"),
        ("after.h", "after_target"),
        ("shared.h", "after_target"),
        ("optional.h", "optional_target"),
    ] {
        assert_eq!(
            fs::read_to_string(src.join("include/lunar").join(header)).unwrap(),
            format!("/* SPDX-License-Identifier: GPL-2.0 */\n/* {provider} */\n")
        );
    }
    for target in ["optional_target", "after_target", "transitive"] {
        assert!(!src.join("lunar").join(target).exists());
        assert!(
            !fs::read_to_string(src.join("lunar/Kconfig"))
                .unwrap()
                .contains(target)
        );
    }
    assert!(!src.join("include/lunar/transitive.h").exists());
}

#[test]
fn lunar_abi_header_is_always_present_and_has_at_most_one_consumer() {
    let project = project();
    let source = &project.sources["android16-6.12"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.11.1").unwrap();
    let case = tmp("lunar-abi-slot");
    let vendor = case.join("vendor");
    const HEADER: &str = "include/lunar/optional_abi.h";
    for id in ["rust/lunar", "consumer", "second"] {
        let dir = vendor.join(id);
        let headers = if id == "rust/lunar" {
            String::new()
        } else {
            format!("\n[integrate.headers]\n\"{HEADER}\" = \"abi.h\"\n")
        };
        write(
            &dir.join("manifest.toml"),
            &format!(
                "name = \"ABI slot test\"\nlicense = {{ spdx = \"GPL-2.0\" }}\n\n[origin]\nkind = \"original\"\n\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"android16-6.12\"]\n\n[preset]\nenable = true\n{headers}"
            ),
        );
        write(
            &dir.join("README.md"),
            "# Fixture\n\nExercise the ABI slot header.\n",
        );
        write(&dir.join("config.toml"), "[enable]\n");
        write(
            &dir.join("build.toml"),
            "[[object]]\nname = \"slot\"\nsources = [\"slot.c\"]\nwhen = \"enable\"\n",
        );
        write(&dir.join("slot.c"), "/* ABI slot test */\n");
        write(&dir.join("abi.h"), "#define CONSUMER_ABI 1\n");
    }
    for (name, consumers) in [
        ("empty", vec![]),
        ("consumer", vec!["consumer"]),
        ("collision", vec!["consumer", "second"]),
        ("upstream", vec![]),
    ] {
        let refs: Vec<_> = std::iter::once("rust/lunar")
            .chain(consumers.iter().copied())
            .map(|id| FeatureRef {
                name: id.into(),
                mode: if id == "rust/lunar" {
                    FeatureMode::Builtin
                } else {
                    FeatureMode::Module
                },
            })
            .collect();
        let specs = feature::load_specs(&vendor, &refs).unwrap();
        let planned = feature::plan(&refs, &specs, source, "abi-slot");
        if name == "collision" {
            let error = planned.unwrap_err().to_string();
            assert!(
                error.contains("both install include/lunar/optional_abi.h"),
                "{error}"
            );
            continue;
        }
        let src = case.join(name);
        for file in ["Kconfig", "Makefile", "Kbuild"] {
            write(
                &src.join(file),
                &fs::read_to_string(top_dir("android16-6.12").join(file)).unwrap(),
            );
        }
        if name == "upstream" {
            write(&src.join(HEADER), "/* existing header */\n");
        }
        let result = feature::integrate(
            &src,
            &StagedView::single(&vendor, Vec::new()),
            &planned.unwrap(),
            &macros,
            &Menu::new("LunarKernel"),
            &Pins::default(),
            &generator(&lunar_runtime()),
        );
        if name == "upstream" {
            assert!(result.unwrap_err().to_string().contains("already exists"));
            assert_eq!(
                fs::read_to_string(src.join(HEADER)).unwrap(),
                "/* existing header */\n"
            );
            continue;
        }
        let record = result.unwrap();
        assert_eq!(
            record
                .headers
                .iter()
                .filter(|h| h.as_str() == HEADER)
                .count(),
            1
        );
        let header = fs::read_to_string(src.join(HEADER)).unwrap();
        if consumers.is_empty() {
            assert!(header.contains("Generated empty Lunar ABI slot"));
            assert!(!header.contains("CONSUMER_ABI"));
        } else {
            assert_eq!(header, "#define CONSUMER_ABI 1\n");
        }
    }
}

#[test]
fn modinfo_is_appended_to_the_staged_source_only() {
    let project = project();
    let case = tmp("v2-modinfo");
    let vendor = golden_info_vendor_dir(&case);
    let original = "// SPDX-License-Identifier: GPL-2.0\n#define pr_fmt(fmt) \"x: \" fmt\nint x;";
    write(&vendor.join("lunar_info/lunar_info.c"), original);
    let block = "\n/* @generated by lunar. Do not edit; run \"lunar build\" to regenerate. */\n#include <linux/module.h>\nMODULE_DESCRIPTION(\"LunarKernel version information in sysfs\");\nMODULE_AUTHOR(\"LunarKernel Developers\");\nMODULE_LICENSE(\"GPL\");\nMODULE_INFO(feature, \"lunar_info\");\nMODULE_INFO(origin, \"original/lunar\");\n";
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let refs = |mode| {
        vec![FeatureRef {
            name: "lunar_info".to_string(),
            mode,
        }]
    };

    let builtin = refs(FeatureMode::Builtin);
    let specs = feature::load_specs_with(
        &StagedView::single(&vendor, Vec::new()),
        &builtin,
        true,
        lunar_core::build::manifest::Vendors::OnDisk {
            runtime: Some(&lunar_runtime()),
        },
        &facts_of(&vendor),
    )
    .unwrap();
    let planned = feature::plan(&builtin, &specs, source, "p").unwrap();
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    let staged = src.join("lunar/lunar_info");
    // Nothing before the original text: its line numbers stay.
    assert_eq!(
        fs::read_to_string(staged.join("lunar_info.c")).unwrap(),
        format!("{original}\n{block}")
    );
    let kbuild = fs::read_to_string(staged.join("Kbuild")).unwrap();
    assert!(
        !kbuild.contains("-include") && !kbuild.contains("LUNAR_MODINFO"),
        "{kbuild}"
    );
    assert!(!staged.join("lunar_modinfo.h").exists());

    let module = refs(FeatureMode::Module);
    let specs = feature::load_specs_with(
        &StagedView::single(&vendor, Vec::new()),
        &module,
        true,
        lunar_core::build::manifest::Vendors::OnDisk {
            runtime: Some(&lunar_runtime()),
        },
        &facts_of(&vendor),
    )
    .unwrap();
    let planned = feature::plan(&module, &specs, source, "p").unwrap();
    let mod_dir = case.join("mod");
    feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(mod_dir.join("lunar_info/lunar_info.c")).unwrap(),
        format!("{original}\n{block}")
    );
    // The vendor source is never written.
    assert_eq!(
        fs::read_to_string(vendor.join("lunar_info/lunar_info.c")).unwrap(),
        original
    );
}

#[test]
fn contributors_are_staged_below_their_host() {
    const HOST: &str = "kernel/sched/demo";
    const OEM: &str = "oems/acme/kernel/sched/demo";
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let vendor = workspace().join("tests/fixtures/vendor-v2");
    let refs = |mode| {
        [HOST, OEM]
            .map(|name| FeatureRef {
                name: name.to_string(),
                mode,
            })
            .to_vec()
    };
    let case = tmp("contributors");

    // Builtin: the contributor's files, Kconfig and Kbuild lines are the host's.
    let builtin = refs(FeatureMode::Builtin);
    let specs = feature::load_specs(&vendor, &builtin).unwrap();
    let planned = feature::plan(&builtin, &specs, source, "p").unwrap();
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let record = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(record.features, [HOST, OEM]);
    let host = src.join("lunar").join(HOST);
    let contrib = host.join("contrib").join(OEM);
    assert_eq!(
        files_below(&contrib),
        ["Kconfig", "demo_oem.c"].map(String::from)
    );
    assert!(!src.join("lunar/oems").exists());
    let kbuild = fs::read_to_string(host.join("Kbuild")).unwrap();
    assert!(
        kbuild.ends_with(&format!(
            "sched_demo-y := core.o util.o\n# contribution of {OEM}\nsched_demo-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_KERNEL_SCHED_DEMO)) += contrib/{OEM}/demo_oem.o\nCFLAGS_contrib/{OEM}/demo_oem.o += -I$(src)\n"
        )),
        "{kbuild}"
    );
    assert!(
        fs::read_to_string(contrib.join("Kconfig"))
            .unwrap()
            .contains("\tselect LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\n")
    );
    assert!(
        fs::read_to_string(host.join("Kconfig"))
            .unwrap()
            .contains("config LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\n\tbool\n")
    );
    assert!(
        fs::read_to_string(src.join("lunar/Kconfig"))
            .unwrap()
            .contains(&format!(
                "source \"lunar/{HOST}/Kconfig\"\nsource \"lunar/{HOST}/contrib/{OEM}/Kconfig\"\n"
            ))
    );
    let makefile = fs::read_to_string(src.join("lunar/Makefile")).unwrap();
    assert!(makefile.contains(&format!("obj-y += {HOST}/\n")));
    assert!(!makefile.contains("oems"), "{makefile}");

    // Module: one module, the host's, with the contributor's arguments and
    // the host option its enable selects.
    let fixture = vendor;
    let vendor = case.join("vendor");
    lunar_core::build::vendor::copy_tree(&fixture, &vendor).unwrap();
    write(
        &vendor.join(OEM).join(feature::EXTERNAL_IMPORTS),
        "0x12345678\tstock_symbol\tstock_provider\tEXPORT_SYMBOL\t\n",
    );
    let module = refs(FeatureMode::Module);
    let specs = feature::load_specs(&vendor, &module).unwrap();
    let planned = feature::plan(&module, &specs, source, "p").unwrap();
    let mod_dir = case.join("mod");
    let staged = feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].name, HOST);
    assert_eq!(
        staged[0].external_imports,
        [PathBuf::from("contrib")
            .join(OEM)
            .join(feature::EXTERNAL_IMPORTS)]
    );
    assert_eq!(
        staged[0].config,
        [
            "CONFIG_LUNAR_KERNEL_SCHED_DEMO=m",
            "CONFIG_LUNAR_OEMS_ACME_KERNEL_SCHED_DEMO=m",
            "CONFIG_LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS=y"
        ]
    );
    assert!(
        staged[0]
            .dir
            .join("contrib")
            .join(OEM)
            .join("demo_oem.c")
            .is_file()
    );
    assert!(!mod_dir.join("oems").exists());
    assert!(
        fs::read_to_string(staged[0].dir.join("Kbuild"))
            .unwrap()
            .contains("sched_demo-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_KERNEL_SCHED_DEMO)) += ")
    );
    assert!(
        fs::read_to_string(staged[0].dir.join("Kbuild"))
            .unwrap()
            .contains("\nccflags-$(CONFIG_LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS) += -DCONFIG_LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS=1\nrustflags-$(CONFIG_LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS) += --cfg CONFIG_LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\nobj-")
    );
    assert!(!kbuild.contains("-DCONFIG_"));
}

#[test]
fn every_contributor_selects_the_oem_hooks_once() {
    let case = tmp("contributor-selects");
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    for (from, to) in [
        ("kernel/sched/demo", "kernel/sched/demo"),
        ("oems/acme/kernel/sched/demo", "oems/acme/kernel/sched/demo"),
        ("oems/acme/kernel/sched/demo", "kernel/sched/demo_ext"),
    ] {
        for file in ["manifest.toml", "config.toml", "build.toml", "README.md"] {
            write(
                &case.join(to).join(file),
                &fs::read_to_string(fixture.join(from).join(file)).unwrap(),
            );
        }
    }
    // A handwritten select of the same symbol is kept once.
    let config = case.join("oems/acme/kernel/sched/demo/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    write(
        &config,
        &text.replace(
            "[enable]\n",
            "[enable]\nselect = { force = [\"LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\"] }\n",
        ),
    );
    let kconfig = |id: &str| {
        let spec = feature::load_v2(
            &case.join(id),
            id,
            false,
            lunar_core::build::manifest::Vendors::OnDisk { runtime: None },
            &Default::default(),
        )
        .unwrap();
        spec.v2.kconfig().unwrap()
    };
    assert_eq!(
        kconfig("oems/acme/kernel/sched/demo")
            .matches("\tselect LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\n")
            .count(),
        1
    );
    // Every contributor selects them, also one outside the host's member vendor.
    assert_eq!(
        kconfig("kernel/sched/demo_ext")
            .matches("\tselect LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\n")
            .count(),
        1
    );
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn contributor_plan(
    vendor: &Path,
    mode: FeatureMode,
    ids: &[&str],
) -> Vec<feature::PlannedFeature> {
    let refs: Vec<FeatureRef> = ["kernel/sched/demo", "oems/acme/kernel/sched/demo"]
        .map(|name| FeatureRef {
            name: name.to_string(),
            mode,
        })
        .to_vec();
    let specs = feature::load_specs(vendor, &refs).unwrap();
    ids.iter()
        .map(|id| feature::PlannedFeature {
            spec: specs[*id].clone(),
            mode,
            layer_config: false,
        })
        .collect()
}

#[test]
fn staging_refuses_a_contributor_without_its_host() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let vendor = workspace().join("tests/fixtures/vendor-v2");
    let case = tmp("contributor-without-host");
    let oem = "oems/acme/kernel/sched/demo";
    let expected = |mode: &str| {
        format!(
            "feature {oem} contributes to kernel/sched/demo, which is not selected in {mode} mode"
        )
    };
    let planned = contributor_plan(&vendor, FeatureMode::Module, &[oem]);
    let err = feature::stage_modules(
        &case.join("mod"),
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), expected("module"));
    let planned = contributor_plan(&vendor, FeatureMode::Builtin, &[oem]);
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        write(
            &src.join(file),
            &fs::read_to_string(top_dir("android14-6.1").join(file)).unwrap(),
        );
    }
    let err = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), expected("builtin"));
}

#[test]
fn staging_refuses_a_host_that_has_the_contributor_directory() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let case = tmp("contributor-directory-taken");
    let vendor = case.join("vendor");
    copy_tree(&workspace().join("tests/fixtures/vendor-v2"), &vendor);
    let oem = "oems/acme/kernel/sched/demo";
    write(
        &vendor
            .join("kernel/sched/demo/contrib")
            .join(oem)
            .join("x.h"),
        "",
    );
    let planned = contributor_plan(&vendor, FeatureMode::Module, &["kernel/sched/demo", oem]);
    let err = feature::stage_modules(
        &case.join("mod"),
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "feature kernel/sched/demo has contrib/{oem}, the directory of its contributor {oem}"
        )
    );
}

/// The plugin's recorded layout files for the runtime request `request` of
/// a builtin staging.
fn runtime_answer(
    request: &lunar_plugin_api::generate::RuntimeRequest,
) -> lunar_plugin_api::generate::RuntimeFiles {
    use lunar_plugin_api::generate::{
        GenerateContext, GenerateMode, GenerateRequest, GenerateUnit,
    };
    let runtime = lunar_runtime();
    let context = GenerateContext {
        runtime: runtime.scan_runtime(),
        marker: lunar_core::infra::generated::BUILD_MARKER.to_string(),
        mode: GenerateMode::Builtin,
        ..GenerateContext::default()
    };
    let unit = GenerateUnit {
        id: runtime.feature.clone(),
        vendor: runtime.vendor.clone(),
        request: GenerateRequest::Runtime(request.clone()),
    };
    support::recorded_generate::generate_answer(&context, &unit)
        .runtime
        .expect("the runtime unit has its files")
}

/// A v2 feature `id` with one C object `object` and the manifest tail
/// `extra` (relations, `[ext]`).
fn write_v2(dir: &Path, id: &str, modes: &str, object: &str, extra: &str) {
    let feature = dir.join(id);
    write(
        &feature.join("manifest.toml"),
        &format!(
            "name = \"{id}\"\n[origin]\nkind = \"original\"\n[support]\nmodes = {modes}\nbranches = [\"*\"]\n[preset]\nenable = true\n{extra}"
        ),
    );
    write(&feature.join("README.md"), "# Fixture\n\nA fixture.\n");
    write(&feature.join("config.toml"), "[enable]\n");
    let build = if id.rsplit('/').next() == Some(object) {
        String::new()
    } else {
        format!(
            "object = [\n  {{\n    name = \"{object}\",\n    sources = [\n      \"{object}.c\",\n    ],\n    when = \"enable\",\n  }},\n]\n"
        )
    };
    write(&feature.join("build.toml"), &build);
    write(
        &feature.join(format!("{object}.c")),
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
}

#[test]
fn ext_layout_is_written_and_declarers_get_their_flags() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let case = tmp("ext-layout");
    let vendor = case.join("vendor");
    write_v2(&vendor, "core/ext", "[\"builtin\"]", "lunar_ext", "");
    write_v2(&vendor, "rust/lunar", "[\"builtin\"]", "lunar_crate", "");
    write(
        &vendor.join("rust/lunar/core/ext_layout.rs"),
        "// the committed default\n",
    );
    write_v2(
        &vendor,
        "tests/core/ext_builtin",
        "[\"builtin\"]",
        "ext_builtin",
        "[ext]\ntask = {\n  size = 16,\n  fork = true,\n  free = true,\n}\nsignal = {\n  size = 8,\n  exec = true,\n}\nrq = {\n  size = 8,\n}\n",
    );
    write_v2(
        &vendor,
        "tests/core/ext_module",
        "[\"builtin\", \"module\"]",
        "lunar_ext_module",
        "[ext]\ntask = {\n  size = 8,\n}\n",
    );
    let selected: Vec<FeatureRef> = [
        ("core/ext", FeatureMode::Builtin),
        ("rust/lunar", FeatureMode::Builtin),
        ("tests/core/ext_module", FeatureMode::Module),
        ("tests/core/ext_builtin", FeatureMode::Builtin),
    ]
    .into_iter()
    .map(|(name, mode)| FeatureRef {
        name: name.to_string(),
        mode,
    })
    .collect();
    let specs = feature::load_specs(&vendor, &selected).unwrap();
    let planned = feature::plan(&selected, &specs, source, "p").unwrap();
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        fs::create_dir_all(&src).unwrap();
        fs::copy(top_dir("android14-6.1").join(file), src.join(file)).unwrap();
    }
    let record = feature::integrate(
        &src,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    assert!(
        record
            .headers
            .contains(&"include/lunar/ext_layout.h".to_string())
    );
    let layout = feature::ext_layout(&planned, Some(&lunar_runtime()))
        .unwrap()
        .unwrap();
    // The files are the plugin's answer for the layout lunar placed.
    let answered = runtime_answer(&layout.request(true));
    let header = fs::read_to_string(src.join("include/lunar/ext_layout.h")).unwrap();
    assert_eq!(header, answered.ext_layout_h);
    assert!(header.contains("#define LUNAR_EXT_TASK_SIZE 24\n"));
    // Callbacks are called only while the feature's enable symbol, derived
    // with the vendor's prefix, is set.
    assert!(header.contains(
        "do { if (IS_ENABLED(CONFIG_LUNAR_TESTS_CORE_EXT_BUILTIN)) lunar_ext_tests_core_ext_builtin_task_fork(child, parent, flags); } while (0)"
    ));
    assert!(!header.contains("CONFIG_TESTS_CORE_EXT_BUILTIN"));
    assert!(header.contains(
        "#define LUNAR_EXT_MODULES(X) \\\n\tX(\"lunar_ext_module\", 16, 8, 0, 0, 0, 0, 0)\n"
    ));
    assert_eq!(
        Some(fs::read_to_string(src.join("lunar/rust/lunar/core/ext_layout.rs")).unwrap()),
        answered.ext_layout_rs
    );
    let flags = |name: &str| {
        format!(
            "ccflags-y += -DLUNAR_EXT_SELF={name}\nrustflags-y += --cfg 'lunar_feature=\"{name}\"'\n"
        )
    };
    let builtin = fs::read_to_string(src.join("lunar/tests/core/ext_builtin/Kbuild")).unwrap();
    assert!(
        builtin.contains(&format!(
            "{}obj-$(CONFIG_LUNAR_TESTS_CORE_EXT_BUILTIN) += ext_builtin.o\n",
            flags("tests_core_ext_builtin")
        )),
        "{builtin}"
    );
    let core = fs::read_to_string(src.join("lunar/core/ext/Kbuild")).unwrap();
    assert!(!core.contains("LUNAR_EXT_SELF"), "{core}");

    let mod_dir = case.join("mod");
    feature::stage_modules(
        &mod_dir,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap();
    let module = fs::read_to_string(mod_dir.join("tests/core/ext_module/Kbuild")).unwrap();
    assert!(module.contains(&flags("tests_core_ext_module")), "{module}");

    // A crate that keeps its default elsewhere fails instead of building
    // with its own default, the layout without areas.
    fs::create_dir_all(vendor.join("rust/lunar/src/core")).unwrap();
    fs::rename(
        vendor.join("rust/lunar/core/ext_layout.rs"),
        vendor.join("rust/lunar/src/core/ext_layout.rs"),
    )
    .unwrap();
    let skew = case.join("skew");
    fs::create_dir_all(&skew).unwrap();
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        fs::copy(top_dir("android14-6.1").join(file), skew.join(file)).unwrap();
    }
    let err = feature::integrate(
        &skew,
        &StagedView::single(&vendor, Vec::new()),
        &planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("has no committed core/ext_layout.rs"),
        "{err:#}"
    );

    // Without core/ext there is no layout to write.
    let planned: Vec<_> = planned
        .into_iter()
        .filter(|f| f.spec.name != "core/ext")
        .collect();
    assert!(
        feature::ext_layout(&planned, Some(&lunar_runtime()))
            .unwrap()
            .is_none()
    );
}

#[test]
fn ext_callbacks_in_module_mode_fail_the_build() {
    let project = project();
    let source = &project.sources["android14-6.1"];
    let case = tmp("ext-module-callbacks");
    let vendor = case.join("vendor");
    write_v2(&vendor, "core/ext", "[\"builtin\"]", "lunar_ext", "");
    write_v2(
        &vendor,
        "tests/core/bad",
        "[\"builtin\", \"module\"]",
        "bad",
        "[ext]\ntask = {\n  size = 8,\n  fork = true,\n}\n",
    );
    let selected = vec![
        FeatureRef {
            name: "core/ext".into(),
            mode: FeatureMode::Builtin,
        },
        FeatureRef {
            name: "tests/core/bad".into(),
            mode: FeatureMode::Module,
        },
    ];
    let specs = feature::load_specs(&vendor, &selected).unwrap();
    let planned = feature::plan(&selected, &specs, source, "p").unwrap();
    let err = feature::ext_layout(&planned, Some(&lunar_runtime()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("planned in module mode"), "{err}");
    let macros = Macros::new(source, Flavor::Gki, None, "2026.10.1").unwrap();
    let src = case.join("src");
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        fs::create_dir_all(&src).unwrap();
        fs::copy(top_dir("android14-6.1").join(file), src.join(file)).unwrap();
    }
    assert!(
        feature::integrate(
            &src,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Menu::new("LunarKernel"),
            &Pins::default(),
            &generator(&lunar_runtime()),
        )
        .is_err()
    );
}

/// The source facts of the features of the vendor tree `vendor`.
fn facts_of(vendor: &Path) -> lunar_core::build::facts::FactsById {
    let index = lunar_core::build::index::VendorIndex::from_dir(vendor).unwrap();
    lunar_core::build::facts::by_id(&index).unwrap()
}

/// A kernel tree of android14-6.1's top-level files in `case`/`name`.
fn kernel_tree(case: &Path, name: &str) -> PathBuf {
    let src = case.join(name);
    for file in ["Kconfig", "Makefile", "Kbuild"] {
        fs::create_dir_all(&src).unwrap();
        fs::copy(top_dir("android14-6.1").join(file), src.join(file)).unwrap();
    }
    src
}

/// The builtin features `ids` of `vendor`, planned for android14-6.1 with
/// the source facts the plugin answered for them.
fn plan_with_facts(vendor: &Path, ids: &[(&str, FeatureMode)]) -> Vec<feature::PlannedFeature> {
    let project = project();
    let selected: Vec<FeatureRef> = ids
        .iter()
        .map(|(name, mode)| FeatureRef {
            name: name.to_string(),
            mode: *mode,
        })
        .collect();
    let index = support::index(vendor);
    let facts = lunar_core::build::facts::by_id(&index).unwrap();
    let specs = feature::load_specs_with(
        &StagedView::single(vendor, Vec::new()),
        &selected,
        true,
        lunar_core::build::manifest::Vendors::OnDisk {
            runtime: Some(&lunar_runtime()),
        },
        &facts,
    )
    .unwrap();
    feature::plan(&selected, &specs, &project.sources["android14-6.1"], "p").unwrap()
}

fn integrate_into(
    src: &Path,
    vendor: &Path,
    planned: &[feature::PlannedFeature],
) -> anyhow::Result<feature::IntegrationRecord> {
    let project = project();
    let macros = Macros::new(
        &project.sources["android14-6.1"],
        Flavor::Gki,
        None,
        "2026.10.1",
    )
    .unwrap();
    feature::integrate(
        src,
        &StagedView::single(vendor, Vec::new()),
        planned,
        &macros,
        &Menu::new("LunarKernel"),
        &Pins::default(),
        &generator(&lunar_runtime()),
    )
}

/// The extension feature, the runtime provider with its committed layout
/// module, and a builtin feature with an `[ext]` task area.
fn ext_vendor(case: &Path) -> PathBuf {
    let vendor = case.join("vendor");
    write_v2(&vendor, "core/ext", "[\"builtin\"]", "lunar_ext", "");
    write_v2(&vendor, "rust/lunar", "[\"builtin\"]", "lunar_crate", "");
    write(
        &vendor.join("rust/lunar/core/ext_layout.rs"),
        "// the committed default\n",
    );
    write_v2(
        &vendor,
        "tests/core/ext_builtin",
        "[\"builtin\"]",
        "ext_builtin",
        "[ext]\ntask = {\n  size = 16,\n  fork = true,\n}\n",
    );
    vendor
}

#[test]
fn an_ext_layout_header_in_the_tree_refuses_the_build_before_anything_is_generated() {
    let case = tmp("ext-header-exists");
    let vendor = ext_vendor(&case);
    let planned = plan_with_facts(
        &vendor,
        &[
            ("core/ext", FeatureMode::Builtin),
            ("rust/lunar", FeatureMode::Builtin),
            ("tests/core/ext_builtin", FeatureMode::Builtin),
        ],
    );
    let src = kernel_tree(&case, "src");
    write(&src.join("include/lunar/ext_layout.h"), "// upstream\n");
    let err = integrate_into(&src, &vendor, &planned).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "the generated header include/lunar/ext_layout.h already exists in the kernel tree"
    );
    assert_eq!(
        fs::read_to_string(src.join("include/lunar/ext_layout.h")).unwrap(),
        "// upstream\n"
    );
    assert!(!src.join("lunar").exists());
}

#[test]
fn the_layout_module_is_judged_before_the_plugin_runs_and_left_alone() {
    use lunar_core::build::generate::StaticGenerate;
    use lunar_plugin_api::generate::{
        GENERATE_SCHEMA_VERSION, GenerateContext, GenerateResult, GenerateUnitResult, RuntimeFiles,
    };
    let case = tmp("ext-layout-owner");
    let vendor = ext_vendor(&case);
    let planned = plan_with_facts(
        &vendor,
        &[
            ("core/ext", FeatureMode::Builtin),
            ("rust/lunar", FeatureMode::Builtin),
            ("tests/core/ext_builtin", FeatureMode::Builtin),
        ],
    );
    // Then the provider gets a nested feature and a contrib/ subtree,
    // which staging copies (planning read the recorded facts without them).
    write_v2(&vendor, "rust/lunar/nested", "[\"builtin\"]", "nested", "");
    write(&vendor.join("rust/lunar/nested/layout.rs"), "// nested\n");
    write(
        &vendor.join("rust/lunar/contrib/x/layout.rs"),
        "// contrib\n",
    );
    let project = project();
    let macros = Macros::new(
        &project.sources["android14-6.1"],
        Flavor::Gki,
        None,
        "2026.10.1",
    )
    .unwrap();
    for (layout, why) in [
        (
            "nested/layout.rs",
            "rust/lunar: the extension area layout cannot replace its ext_layout \"nested/layout.rs\": it is below the nested feature nested",
        ),
        (
            "contrib/x/layout.rs",
            "rust/lunar: the extension area layout cannot replace its ext_layout \"contrib/x/layout.rs\": it is below contrib/",
        ),
    ] {
        let mut runtime = lunar_runtime();
        runtime.declared.ext_layout = layout.to_string();
        let calls = std::cell::Cell::new(0);
        let source = StaticGenerate(|context: &GenerateContext| {
            calls.set(calls.get() + 1);
            GenerateResult {
                schema_version: GENERATE_SCHEMA_VERSION,
                units: context
                    .units
                    .iter()
                    .map(|unit| GenerateUnitResult {
                        id: unit.id.clone(),
                        runtime: matches!(
                            unit.request,
                            lunar_plugin_api::generate::GenerateRequest::Runtime(_)
                        )
                        .then(|| RuntimeFiles {
                            ext_layout_h: "// h\n".to_string(),
                            ext_layout_rs: Some("// replaced\n".to_string()),
                        }),
                        ..GenerateUnitResult::default()
                    })
                    .collect(),
            }
        });
        let src = kernel_tree(&case, &format!("src-{}", layout.replace('/', "-")));
        let err = feature::integrate(
            &src,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Menu::new("LunarKernel"),
            &Pins::default(),
            &Generator {
                runtime: Some(&runtime),
                scope: Scope::All("lunar"),
                source: Some(&source),
            },
        )
        .unwrap_err();
        assert_eq!(format!("{err:#}"), why);
        assert_eq!(calls.get(), 0, "the plugin does not run");
        let committed = fs::read_to_string(vendor.join("rust/lunar").join(layout)).unwrap();
        let staged = fs::read_to_string(src.join("lunar/rust/lunar").join(layout)).unwrap();
        assert_eq!(staged, committed, "the staged file keeps its bytes");
        assert!(!src.join("include/lunar/ext_layout.h").exists());
    }
}

#[test]
fn a_plan_with_the_extension_feature_but_no_builtin_runtime_stages_only_the_header() {
    let case = tmp("ext-no-runtime");
    let vendor = ext_vendor(&case);
    // A callback owner that the configuration turns off still takes part,
    // and its callbacks are called only while it is on.
    let manifest = vendor.join("tests/core/ext_builtin/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace("enable = true", "enable = false")).unwrap();
    write_v2(
        &vendor,
        "tests/core/ext_module",
        "[\"builtin\", \"module\"]",
        "lunar_ext_module",
        "[ext]\ntask = {\n  size = 8,\n}\n",
    );
    let planned = plan_with_facts(
        &vendor,
        &[
            ("core/ext", FeatureMode::Builtin),
            ("tests/core/ext_builtin", FeatureMode::Builtin),
            ("tests/core/ext_module", FeatureMode::Module),
        ],
    );
    let src = kernel_tree(&case, "src");
    let record = integrate_into(&src, &vendor, &planned).unwrap();
    assert!(
        record
            .headers
            .contains(&"include/lunar/ext_layout.h".to_string())
    );
    let layout = feature::ext_layout(&planned, Some(&lunar_runtime()))
        .unwrap()
        .unwrap();
    let request = layout.request(false);
    assert!(!request.provider_builtin);
    let answered = runtime_answer(&request);
    assert_eq!(answered.ext_layout_rs, None);
    let header = fs::read_to_string(src.join("include/lunar/ext_layout.h")).unwrap();
    assert_eq!(header, answered.ext_layout_h);
    assert!(header.contains(
        "do { if (IS_ENABLED(CONFIG_LUNAR_TESTS_CORE_EXT_BUILTIN)) lunar_ext_tests_core_ext_builtin_task_fork(child, parent, flags); } while (0)"
    ));
    assert!(
        header.contains("X(\"lunar_ext_module\", 16, 8, 0, 0, 0, 0, 0)"),
        "{header}"
    );
    assert!(!src.join("lunar/rust").exists());
}

/// A builtin Rust feature `id` with one object `object` over `main.rs`
/// and the further files `files`.
fn write_rust(vendor: &Path, id: &str, object: &str, files: &[(&str, &str)]) {
    let feature = vendor.join(id);
    write(
        &feature.join("manifest.toml"),
        &format!(
            "name = \"{id}\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
        ),
    );
    write(&feature.join("README.md"), "# Fixture\n\nA fixture.\n");
    write(&feature.join("config.toml"), "[enable]\n");
    write(
        &feature.join("build.toml"),
        &format!(
            "[rust]\n\n[[object]]\nname = \"{object}\"\nsources = [\n  \"main.rs\",\n]\nwhen = \"enable\"\n"
        ),
    );
    for (path, text) in files {
        write(&feature.join(path), text);
    }
}

const TRACE_EVENTS: &str = "// SPDX-License-Identifier: GPL-2.0\nlunar::trace_system! {\n    name: NAME,\n}\n\n#[lunar::trace_event]\nfn NAME_tick(#[c_type = \"pid_t\"] pid: i32, value: u32) {\n    \"pid=%d value=%u\"\n}\n";

#[test]
fn trace_events_go_to_a_renamed_root_and_to_a_trace_file() {
    let case = tmp("trace-staging");
    let vendor = case.join("vendor");
    write_rust(
        &vendor,
        "tests/trace/root",
        "trace_root",
        &[("main.rs", &TRACE_EVENTS.replace("NAME", "root_events"))],
    );
    write_rust(
        &vendor,
        "tests/trace/file",
        "trace_file",
        &[
            (
                "main.rs",
                "// SPDX-License-Identifier: GPL-2.0\nmod trace;\n",
            ),
            ("trace.rs", &TRACE_EVENTS.replace("NAME", "file_events")),
        ],
    );
    let planned = plan_with_facts(
        &vendor,
        &[
            ("tests/trace/root", FeatureMode::Builtin),
            ("tests/trace/file", FeatureMode::Builtin),
        ],
    );
    let src = kernel_tree(&case, "src");
    integrate_into(&src, &vendor, &planned).unwrap();
    for (dir, system, appended, root) in [
        (
            "tests/trace/root",
            "root_events",
            "trace_root_main.rs",
            "trace_root_main.rs",
        ),
        (
            "tests/trace/file",
            "file_events",
            "trace.rs",
            "trace_file_main.rs",
        ),
    ] {
        let staged = src.join("lunar").join(dir);
        let types = fs::read_to_string(staged.join(appended)).unwrap();
        let original = fs::read_to_string(vendor.join(dir).join(if appended == "trace.rs" {
            "trace.rs"
        } else {
            "main.rs"
        }))
        .unwrap();
        assert!(types.starts_with(&original), "{dir}: {types}");
        assert!(
            types[original.len()..].contains("mod __lunar_trace_types"),
            "{dir}: {types}"
        );
        assert!(
            types.contains(&format!(
                "pub(crate) type {system}_tick = unsafe extern \"C\" fn("
            )),
            "{dir}: {types}"
        );
        if appended != root {
            assert_eq!(
                fs::read_to_string(staged.join(root)).unwrap(),
                "// SPDX-License-Identifier: GPL-2.0\nmod trace;\n"
            );
        }
        let header = fs::read_to_string(staged.join(format!("{system}.gen.h"))).unwrap();
        assert!(
            header.contains(&format!("#define TRACE_SYSTEM {system}\n")),
            "{header}"
        );
        let c = fs::read_to_string(staged.join("lunar_traces.gen.c")).unwrap();
        assert!(
            c.ends_with(&format!("#include \"{system}.gen.h\"\n")),
            "{c}"
        );
        let kbuild = fs::read_to_string(staged.join("Kbuild")).unwrap();
        assert!(kbuild.contains("ccflags-y += -I$(src)/.\n"), "{kbuild}");
        assert!(kbuild.contains(" lunar_traces.gen.o\n"), "{kbuild}");
    }
}

#[test]
fn staging_judges_native_exports_against_the_default_baseline_only() {
    let case = tmp("native-baselines");
    let vendor = case.join("vendor");
    let row = |crc: &str, kind: &str| format!("{crc}\tdemo_value\t-\t{kind}\t\n");
    write_rust(
        &vendor,
        "tests/exports/demo",
        "native_demo",
        &[
            (
                "main.rs",
                "// SPDX-License-Identifier: GPL-2.0\n#[lunar::export(gpl)] fn demo_value(x: u32) -> u32 { x }\n",
            ),
            (
                "abi/expected-exports.symvers",
                &row("0x12345678", "EXPORT_SYMBOL_GPL"),
            ),
            // The baseline of the build's source, deliberately unlike the
            // default: staging generates from the default alone.
            (
                "abi/expected-exports.android14-6.1.symvers",
                &format!(
                    "{}{}",
                    row("0x87654321", "EXPORT_SYMBOL"),
                    "0x1\tother\t-\tEXPORT_SYMBOL\t\n"
                ),
            ),
        ],
    );
    let planned = plan_with_facts(&vendor, &[("tests/exports/demo", FeatureMode::Builtin)]);
    let src = kernel_tree(&case, "src");
    integrate_into(&src, &vendor, &planned).unwrap();
    let staged = src.join("lunar/tests/exports/demo");
    let c = fs::read_to_string(staged.join("lunar_exports.gen.c")).unwrap();
    assert!(
        c.contains("LUNAR_RUST_EXPORT_GPL(unsigned int, demo_value,"),
        "{c}"
    );
    let root = fs::read_to_string(staged.join("native_demo_main.rs")).unwrap();
    assert!(root.contains("mod __lunar_export_types"), "{root}");
    assert!(
        fs::read_to_string(staged.join("Kbuild"))
            .unwrap()
            .contains("native_demo-y := native_demo_main.o lunar_exports.gen.o\n")
    );
    // With the default unlike the declaration, staging fails before
    // anything is generated, even though the source's baseline matches.
    write(
        &vendor.join("tests/exports/demo/abi/expected-exports.symvers"),
        &row("0x12345678", "EXPORT_SYMBOL"),
    );
    write(
        &vendor.join("tests/exports/demo/abi/expected-exports.android14-6.1.symvers"),
        &row("0x12345678", "EXPORT_SYMBOL_GPL"),
    );
    let src = kernel_tree(&case, "again");
    let err = integrate_into(&src, &vendor, &planned).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "demo_value: GPL/namespace mismatch against committed baseline"
    );
    let again = src.join("lunar/tests/exports/demo");
    assert!(!again.join("lunar_exports.gen.c").exists());
    assert!(
        !fs::read_to_string(again.join("native_demo_main.rs"))
            .unwrap()
            .contains("__lunar_export_types")
    );
}
