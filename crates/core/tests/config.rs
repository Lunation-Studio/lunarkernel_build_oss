// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::config::device::names_as_written;
use lunar_core::config::{FeatureMode, Flavor, Generation, Jobs, Project, Repo, UnameMode};
use lunar_core::infra::error::{ConfigError, ErrorReport, error_report};
use lunar_core::source::version::{self, Channel, Date};

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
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

fn temp_project(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("config-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let root = fixture_project();
    fs::copy(root.join("lunar.toml"), dir.join("lunar.toml")).unwrap();
    fs::copy(root.join("toolchains.toml"), dir.join("toolchains.toml")).unwrap();
    // The lock holds the module groups of the source repository vendors.
    fs::copy(root.join("lunar.lock"), dir.join("lunar.lock")).unwrap();
    // Every source template of lunar, then the fixture's own sources over
    // them, as project files the tests edit.
    copy_dir(
        &workspace().join("templates/project/sources"),
        &dir.join("sources"),
    );
    for sub in ["sources", "profiles", "releases", "boards"] {
        copy_dir(&root.join(sub), &dir.join(sub));
    }
    dir
}

/// The whole `vendor` array of the project's lunar.toml.
fn vendor_array(root: &Path) -> String {
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    let start = text.find("vendor = [\n").unwrap();
    let end = start + text[start..].find("\n]\n").unwrap() + 3;
    text[start..end].to_string()
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(
        text.contains(from),
        "{from:?} not found in {}",
        path.display()
    );
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

/// The report of `err` as lunar prints it, and its message.
fn report_of(err: ConfigError) -> (ErrorReport, String) {
    let message = err.to_string();
    (error_report(&err.into()), message)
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

fn load_error(root: &Path) -> String {
    Project::load(root).unwrap_err().to_string()
}

#[test]
fn layer_relations_reject_unknown_keys_and_invalid_ids() {
    let root = temp_project("layer-relation-input");
    for file in [
        "boards/oem/xiaomi/oem.toml",
        "boards/oem/xiaomi/os/hyperos4.toml",
    ] {
        let path = root.join(file);
        let original = fs::read_to_string(&path).unwrap();
        let oem = file.ends_with("/oem.toml");
        let marker = "  relations = {\n";
        assert!(
            !oem || original.contains(marker),
            "{marker:?} not found in {file}"
        );
        let with_relation = |id: &str, relation: &str, target: &str| {
            let entry = format!("\"{id}\" = {{ {relation} = [\"{target}\"] }},\n");
            if oem {
                original.replacen(marker, &format!("{marker}{entry}"), 1)
            } else {
                format!(
                    "{original}\n[kernel]\n\"android16-6.12\" = {{\n  relations = {{ {entry} }},\n}}\n"
                )
            }
        };
        for key in ["optional", "corequires", "after", "unknown"] {
            fs::write(&path, with_relation("core/info", key, "core/hooks")).unwrap();
            let error = load_error(&root);
            assert!(
                error.contains(file) && error.contains(&format!("unknown field `{key}`")),
                "{error}"
            );
        }
        for (id, target, reason) in [
            ("../bad", "core/hooks", "not a feature ID"),
            ("core/info", "../bad", "not a feature ID"),
            ("core/info", "core/info", "feature itself"),
        ] {
            for relation in ["requires", "conflicts"] {
                fs::write(&path, with_relation(id, relation, target)).unwrap();
                let error = load_error(&root);
                assert!(error.contains(file) && error.contains(reason), "{error}");
            }
        }
        fs::write(&path, original).unwrap();
    }
}

#[test]
fn qemu_table_is_validated() {
    let project = Project::load(&fixture_project()).unwrap();
    let qemu = &project.config.qemu;
    assert!(
        qemu.busybox_url
            .starts_with("https://snapshot.debian.org/file/")
    );
    assert_eq!(qemu.busybox_sha256.len(), 64);

    assert!(qemu.boot_after_build);
    let root = temp_project("qemu-boot-off");
    edit(
        &root.join("lunar.toml"),
        "boot_after_build = true",
        "boot_after_build = false",
    );
    assert!(!Project::load(&root).unwrap().config.qemu.boot_after_build);
    let root = temp_project("qemu-boot-default");
    let lunar_toml = root.join("lunar.toml");
    let text = fs::read_to_string(&lunar_toml).unwrap();
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("boot_after_build"))
        .collect();
    fs::write(&lunar_toml, kept.join("\n")).unwrap();
    assert!(Project::load(&root).unwrap().config.qemu.boot_after_build);
    let root = temp_project("qemu-boot-type");
    edit(
        &root.join("lunar.toml"),
        "boot_after_build = true",
        "boot_after_build = \"yes\"",
    );
    assert!(load_error(&root).contains("boot_after_build"));

    let root = temp_project("qemu-missing");
    let lunar_toml = root.join("lunar.toml");
    let text = fs::read_to_string(&lunar_toml).unwrap();
    let start = text.find("[qemu]").unwrap();
    let end = text.find("[release]").unwrap();
    fs::write(&lunar_toml, format!("{}{}", &text[..start], &text[end..])).unwrap();
    // Without the table, lunar's defaults are this repository's values.
    let defaults = Project::load(&root).unwrap().config.qemu;
    assert_eq!(defaults.busybox_url, qemu.busybox_url);
    assert_eq!(defaults.busybox_sha256, qemu.busybox_sha256);
    assert!(defaults.boot_after_build);

    let root = temp_project("qemu-unknown");
    edit(
        &root.join("lunar.toml"),
        "[qemu]\n",
        "[qemu]\nunexpected = true\n",
    );
    let error = load_error(&root);
    assert!(
        error.contains("unknown field") && error.contains("unexpected"),
        "{error}"
    );

    let root = temp_project("qemu-url");
    edit(
        &root.join("lunar.toml"),
        "busybox_url = \"https://",
        "busybox_url = \"http://",
    );
    let error = load_error(&root);
    assert!(
        error.contains("qemu.busybox_url \"http://") && error.contains("must be an https URL"),
        "{error}"
    );

    let root = temp_project("qemu-sha");
    edit(
        &root.join("lunar.toml"),
        &format!("busybox_sha256 = \"{}\"", qemu.busybox_sha256),
        "busybox_sha256 = \"C833BE48\"",
    );
    assert!(load_error(&root).contains("qemu.busybox_sha256 must be 64 lowercase hex digits"));
}

#[test]
fn external_paths_are_validated() {
    let with_path = |root: &Path, path: &str| {
        edit(
            &root.join("lunar.toml"),
            "    id = \"qcom-dataipa\",\n",
            &format!("    id = \"qcom-dataipa\",\n    path = {path:?},\n"),
        );
    };
    let root = temp_project("external-path-ok");
    with_path(&root, "drivers/platform");
    let project = Project::load(&root).unwrap();
    let ipa = project
        .config
        .externals
        .iter()
        .find(|e| e.id == "qcom-dataipa")
        .unwrap();
    assert_eq!(ipa.path.as_deref(), Some("drivers/platform"));
    let msm = project
        .config
        .externals
        .iter()
        .find(|e| e.id == "qcom-msm-6.1")
        .unwrap();
    assert_eq!(msm.path, None);

    for bad in ["/wlan", "wlan/", "wlan//x", "wlan/../x", "./wlan", "wlan x"] {
        let root = temp_project("external-path-bad");
        with_path(&root, bad);
        let error = load_error(&root);
        assert!(
            error.contains("external qcom-dataipa: path"),
            "{bad}: {error}"
        );
    }
}

#[test]
fn repository_config_loads() {
    let project = Project::load(&fixture_project()).unwrap();
    assert_eq!(project.sources.len(), 7);
    let ogki = &project.sources["oneplus-sm8650-android14-6.1"];
    assert_eq!(ogki.flavor, Flavor::Ogki);
    assert!(matches!(ogki.repo, Repo::Manifest { .. }));
    let profile = &project.profiles["gki-android14-6.1"];
    assert_eq!(profile.uname, UnameMode::Lunar);
    // The [modules] table belongs to the vendor's module blocklist plugin.
    assert!(profile.writes_plugin_keys());
    assert!(project.config.release.ogki.install_warning.is_some());
    let modules = &project.profiles["gki-android14-6.1-modules"];
    assert_eq!(
        modules.features[0].mode,
        lunar_core::config::FeatureMode::Builtin
    );
    assert_eq!(modules.features[1].name, "core/info");
    assert_eq!(
        modules.features[1].mode,
        lunar_core::config::FeatureMode::Module
    );
    assert!(modules.writes_plugin_keys());
    let forced = &project.profiles["gki-android14-6.1-forceload"];
    assert_eq!(forced.features, profile.features);
    // Checked against the vendor's plugins only when a command reads them.
    assert!(forced.writes_plugin_keys());
    assert!(forced.checked_keys().is_err());
    let p612 = &project.profiles["gki-android16-6.12"];
    assert_eq!(p612.source, "android16-6.12");
    assert_eq!(p612.features.len(), 2);
    assert!(p612.writes_plugin_keys());
    let android14 = &project.sources["android14-6.1"];
    assert_eq!(android14.kmi.stg, "android/abi_gki_aarch64.stg");
    assert_eq!(
        android14.layout.protected_exports,
        ["android/abi_gki_protected_exports_aarch64"]
    );
    let android16 = &project.sources["android16-6.12"];
    assert_eq!(android16.kmi.stg, "gki/aarch64/abi.stg");
    assert_eq!(android16.kmi.symbol_lists, ["gki/aarch64/symbols"]);
    assert!(android16.layout.protected_exports.is_empty());
    assert_eq!(
        android16.build.make_vars["KBUILD_GENDWARFKSYMS_STABLE"],
        "1"
    );
    assert!(
        !android14
            .build
            .make_vars
            .contains_key("KBUILD_GENDWARFKSYMS_STABLE")
    );
    assert_eq!(
        android16.build.make_vars["RUSTC_FORCE_RUSTC_VERSION"],
        "rustc-android"
    );
    assert!(
        !android14
            .build
            .make_vars
            .contains_key("RUSTC_FORCE_RUSTC_VERSION")
    );
    assert_eq!(
        android16.build.make_vars["CLANG_AUTOFDO_PROFILE"],
        "$(srctree)/gki/aarch64/afdo/kernel.afdo"
    );
    assert_eq!(android14.build.signing_key, "module_signing");
    assert_eq!(android16.build.signing_key, "module_signing-android16-6.12");
    assert!(android16.toolchain.subdirs.is_empty());
    let android17 = &project.sources["android17-6.18"];
    assert_eq!(android17.kmi.generation, Generation::Value(5));
    assert_eq!(android17.kmi.stg, "gki/aarch64/abi.stg");
    assert_eq!(android17.kmi.symbol_lists, ["gki/aarch64/symbols"]);
    assert!(android17.layout.protected_exports.is_empty());
    for (key, value) in [
        ("KBUILD_GENDWARFKSYMS_STABLE", "1"),
        ("RUSTC_FORCE_RUSTC_VERSION", "rustc-android"),
        (
            "CLANG_AUTOFDO_PROFILE",
            "$(srctree)/gki/aarch64/afdo/kernel.afdo",
        ),
    ] {
        assert_eq!(android17.build.make_vars[key], value, "{key}");
    }
    assert_eq!(android17.build.signing_key, "module_signing-android17-6.18");
    assert_eq!(
        android17.toolchain.subdirs["kernel-build-tools"],
        "linux_musl-x86"
    );
    let profile = &project.profiles["gki-android17-6.18"];
    assert_eq!(profile.source, "android17-6.18");
    assert_eq!(profile.tag, "android17-6.18-2026-06_r66");
    let features: Vec<&str> = profile.features.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        features,
        ["core/hooks", "core/info", "sched/proxy_exec_off"]
    );
    // No 6.18 flashable zip until the packager checks the device.
    assert!(profile.ak3().is_none());
    for source in project.sources.values() {
        for component in &source.toolchain.components {
            assert!(project.toolchains.component.contains_key(component));
        }
    }
}

/// A project with only `lunar.toml` and `toolchains.toml` (plus `extra`,
/// path to text).
fn bare_project(name: &str, extra: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("config-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for file in ["lunar.toml", "toolchains.toml"] {
        fs::copy(fixture_project().join(file), dir.join(file)).unwrap();
    }
    for (path, text) in extra {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

#[test]
fn a_project_has_only_the_sources_it_writes() {
    let root = bare_project("no-sources", &[]);
    let project = Project::load(&root).unwrap();
    assert!(project.sources.is_empty());
    assert!(project.toolchains.component.contains_key("clang"));
    let (report, _) = report_of(project.source("android16-6.12").unwrap_err());
    assert_eq!(report.code, "config.source_missing");
    assert_eq!(report.next, ["lunar init --source android16-6.12"]);
    let (report, _) = report_of(project.source("vendor-x").unwrap_err());
    assert_eq!(report.code, "source.unknown");

    // The fixture's sources are the files of this repository, byte for byte.
    let repo = Project::load(&fixture_project()).unwrap();
    let ids: Vec<&str> = repo.sources.keys().map(String::as_str).collect();
    assert_eq!(
        ids,
        [
            "android12-5.10",
            "android13-5.15",
            "android14-6.1",
            "android15-6.6",
            "android16-6.12",
            "android17-6.18",
            "oneplus-sm8650-android14-6.1"
        ]
    );
}

#[test]
fn a_project_without_toolchains_toml_is_told_to_run_init() {
    let root = bare_project("no-toolchains", &[]);
    fs::remove_file(root.join("toolchains.toml")).unwrap();
    let (report, _) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.toolchains_missing");
    assert_eq!(report.next, ["lunar init"]);
}

#[test]
fn a_toolchains_toml_that_does_not_load_is_not_missing() {
    // A directory in its place is reported as unreadable, and init would
    // keep it.
    let root = bare_project("toolchains-dir", &[]);
    fs::remove_file(root.join("toolchains.toml")).unwrap();
    fs::create_dir(root.join("toolchains.toml")).unwrap();
    let (report, message) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.invalid", "{report:?}");
    assert!(
        message.contains("toolchains.toml: cannot read"),
        "{message}"
    );

    // Without it, an error of lunar.toml comes first: of its syntax, or of
    // its content (the template names no vendor).
    let root = bare_project(
        "toolchains-missing-bad-lunar",
        &[("lunar.toml", "vendor = [\n")],
    );
    fs::remove_file(root.join("toolchains.toml")).unwrap();
    let (report, _) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.invalid", "{report:?}");
    assert!(
        report
            .at
            .as_deref()
            .is_some_and(|at| at.starts_with("lunar.toml:")),
        "{report:?}"
    );
    let root = bare_project("toolchains-missing-no-vendor", &[]);
    fs::remove_file(root.join("lunar.toml")).unwrap();
    lunar_core::config::init::init(&root, &[]).unwrap();
    fs::remove_file(root.join("toolchains.toml")).unwrap();
    let (report, message) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.invalid", "{report:?}");
    assert!(message.contains("vendor is missing"), "{message}");
}

#[test]
fn a_source_that_does_not_load_is_not_missing() {
    let profile =
        fs::read_to_string(fixture_project().join("profiles/gki-android16-6.12.toml")).unwrap();
    for (name, source) in [
        ("source-syntax", "id = [\n"),
        ("source-schema", "id = \"android16-6.12\"\n"),
    ] {
        let root = bare_project(
            name,
            &[
                ("profiles/gki-android16-6.12.toml", &profile),
                ("sources/android16-6.12.toml", source),
            ],
        );
        let (report, message) = report_of(Project::load(&root).unwrap_err());
        assert_eq!(report.code, "config.invalid", "{name}: {report:?}");
        assert!(message.contains("sources/android16-6.12.toml"), "{message}");
    }
}

#[test]
fn a_profile_on_a_source_the_project_lacks_is_told_to_add_it() {
    let profile =
        fs::read_to_string(fixture_project().join("profiles/gki-android16-6.12.toml")).unwrap();
    let root = bare_project(
        "source-missing",
        &[("profiles/gki-android16-6.12.toml", &profile)],
    );
    let (report, message) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.source_missing", "{report:?}");
    assert_eq!(report.next, ["lunar init --source android16-6.12"]);
    assert!(
        message.contains("source \"android16-6.12\" does not exist in sources/"),
        "{message}"
    );

    // A source lunar has no template of is the project's to write.
    let own = profile.replace("source = \"android16-6.12\"", "source = \"vendor-x\"");
    let root = bare_project(
        "source-missing-own",
        &[("profiles/gki-android16-6.12.toml", &own)],
    );
    let (report, _) = report_of(Project::load(&root).unwrap_err());
    assert_eq!(report.code, "config.source_missing", "{report:?}");
    let hint = report.hint.unwrap_or_default();
    assert!(hint.contains("write sources/vendor-x.toml"), "{hint}");
}

#[test]
fn a_source_is_checked_against_the_project_toolchains() {
    // Only clang: the components the source needs are not merged in from
    // anywhere.
    let toolchains = "[component]\nclang = { repo = \"https://example.com/clang\" }\n";
    let root = bare_project("toolchains-own", &[("toolchains.toml", toolchains)]);
    let project = Project::load(&root).unwrap();
    assert_eq!(
        project.toolchains.component.keys().collect::<Vec<_>>(),
        ["clang"]
    );
    let source =
        fs::read_to_string(workspace().join("templates/project/sources/android16-6.12.toml"))
            .unwrap();
    let root = bare_project(
        "toolchains-own-source",
        &[
            ("toolchains.toml", toolchains),
            ("sources/android16-6.12.toml", &source),
        ],
    );
    let err = Project::load(&root).unwrap_err().to_string();
    assert!(err.contains("sources/android16-6.12.toml: "), "{err}");
    assert!(err.contains("is not defined in toolchains.toml"), "{err}");
}

#[test]
fn a_project_source_is_read_from_its_file() {
    let template =
        fs::read_to_string(workspace().join("templates/project/sources/android14-6.1.toml"))
            .unwrap();
    let own = template.replace(
        "url = \"https://android.googlesource.com/kernel/common\"",
        "url = \"https://example.com/kernel/common\"",
    );
    assert_ne!(own, template);
    let root = bare_project("source-own", &[("sources/android14-6.1.toml", &own)]);
    let project = Project::load(&root).unwrap();
    assert!(
        format!("{:?}", project.sources["android14-6.1"].repo).contains("example.com"),
        "{:?}",
        project.sources["android14-6.1"].repo
    );
    let broken = template.replace("arch = \"arm64\"", "arch = \"arm64\"\ncolour = 1");
    let root = bare_project("source-broken", &[("sources/android14-6.1.toml", &broken)]);
    let err = Project::load(&root).unwrap_err().to_string();
    assert!(err.contains("sources/android14-6.1.toml: "), "{err}");
}

/// `text` without the top-level tables named in `tables`.
fn without_tables(text: &str, tables: &[&str]) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.starts_with('[') {
            skipping = tables.iter().any(|t| line == format!("[{t}]"));
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[test]
fn the_tool_defaults_of_lunar_toml_are_the_values_this_repository_used() {
    let full = fs::read_to_string(fixture_project().join("lunar.toml")).unwrap();
    let tables = ["general", "container", "ak3", "ccache", "qemu"];
    let minimal = without_tables(&full, &tables);
    for table in tables {
        assert!(!minimal.contains(&format!("[{table}]")), "{table}");
    }
    let root = bare_project("lunar-toml-defaults", &[("lunar.toml", &minimal)]);
    let project = Project::load(&root).unwrap();
    let repo = Project::load(&fixture_project()).unwrap();
    let json = |config: &lunar_core::config::ProjectConfig| serde_json::to_value(config).unwrap();
    assert_eq!(json(&project.config), json(&repo.config));
    let values = lunar_core::config::config_values(&minimal, &project.config);
    let origin = |key: &str| values.iter().find(|v| v.key == key).unwrap().origin;
    assert_eq!(origin("general.generate_modinfo"), "default");
    assert_eq!(origin("qemu.busybox_sha256"), "default");
    assert_eq!(origin("container.image"), "default");
    assert_eq!(origin("policy.remove_protected_exports"), "lunar.toml");
    assert_eq!(origin("release.gki.public_repo"), "lunar.toml");
    // A key overrides its default alone.
    let one = minimal.replace("[policy]", "[ccache]\nmax_size = \"9G\"\n\n[policy]");
    let root = bare_project("lunar-toml-one-key", &[("lunar.toml", &one)]);
    let project = Project::load(&root).unwrap();
    assert_eq!(project.config.ccache.max_size, "9G");
    assert!(project.config.ccache.enabled);
}

#[test]
fn discover_finds_nearest_lunar_toml() {
    let root = fixture_project();
    assert_eq!(Project::discover(&root.join("sources")).unwrap(), root);
}

#[test]
fn unknown_top_level_field_is_rejected() {
    let root = temp_project("unknown-top-level");
    edit(
        &root.join("sources/android14-6.1.toml"),
        "arch = \"arm64\"",
        "arch = \"arm64\"\ncolour = \"blue\"",
    );
    let err = load_error(&root);
    assert!(err.contains("sources/android14-6.1.toml"), "{err}");
    assert!(
        err.contains("unknown field") && err.contains("colour"),
        "{err}"
    );
}

#[test]
fn unknown_field_in_tagged_repo_table_is_rejected() {
    let root = temp_project("unknown-repo-field");
    edit(
        &root.join("sources/android15-6.6.toml"),
        "tag_glob = \"android15-6.6-*\"",
        "tag_glob = \"android15-6.6-*\"\nmirror = \"x\"",
    );
    let err = load_error(&root);
    assert!(err.contains("mirror"), "{err}");
}

#[test]
fn unknown_fields_in_other_files_are_rejected() {
    let root = temp_project("unknown-other");
    edit(
        &root.join("lunar.toml"),
        "jobs = \"auto\"",
        "jobs = \"auto\"\nthreads = 4",
    );
    edit(
        &root.join("profiles/gki-android14-6.1.toml"),
        "image = \"Image\",",
        "image = \"Image\",\ndevice_check = true,",
    );
    edit(
        &root.join("toolchains.toml"),
        "subdir = \"clang-{version}\",",
        "subdir = \"clang-{version}\",\nbranch = \"x\",",
    );
    let err = load_error(&root);
    assert!(err.contains("3 configuration problems"), "{err}");
    assert!(
        err.contains("threads") && err.contains("device_check") && err.contains("branch"),
        "{err}"
    );
}

#[test]
fn profile_release_name() {
    let root = temp_project("profile-release");
    let path = root.join("profiles/gki-android14-6.1.toml");
    edit(
        &path,
        "[modules]",
        "[release]\nname = \"luna\"\n\n[modules]",
    );
    let project = Project::load(&root).unwrap();
    let profile = project.profile("gki-android14-6.1").unwrap();
    assert_eq!(profile.release.as_ref().unwrap().name, "luna");
    // The rule of [release] name in lunar.toml.
    edit(&path, "name = \"luna\"", "name = \"-luna\"");
    let err = load_error(&root);
    assert!(
        err.contains(
            "gki-android14-6.1.toml: release.name \"-luna\" must start with a letter or digit"
        ),
        "{err}"
    );
    // Only name.
    edit(&path, "name = \"-luna\"", "name = \"luna\"\nchannels = {}");
    let err = load_error(&root);
    assert!(err.contains("unknown field `channels`"), "{err}");
    // A stock uname has no {name}.
    edit(&path, "name = \"luna\"\nchannels = {}", "name = \"luna\"");
    edit(
        &path,
        "uname = \"lunar\"",
        "uname = { stock = \"android14-11-g1234\" }",
    );
    let err = load_error(&root);
    assert!(
        err.contains("[release] cannot be written with uname = { stock = ... }"),
        "{err}"
    );
}

#[test]
fn id_must_equal_file_stem() {
    let root = temp_project("id-stem");
    edit(
        &root.join("sources/android13-5.15.toml"),
        "id = \"android13-5.15\"",
        "id = \"android13-5.15-x\"",
    );
    let err = load_error(&root);
    assert!(err.contains("must equal the file name stem"), "{err}");
}

#[test]
fn profile_flavor_must_match_source() {
    let root = temp_project("profile-flavor");
    edit(
        &root.join("profiles/gki-android14-6.1.toml"),
        "flavor = \"gki\"",
        "flavor = \"ogki\"",
    );
    let err = load_error(&root);
    assert!(err.contains("cannot be mixed"), "{err}");
}

#[test]
fn profile_name_and_source_are_checked() {
    let root = temp_project("profile-refs");
    edit(
        &root.join("profiles/gki-android14-6.1.toml"),
        "tag = \"android14-6.1-2025-06_r17\"",
        "tag = \"latest\"",
    );
    edit(
        &root.join("profiles/gki-android14-6.1.toml"),
        "source = \"android14-6.1\"",
        "source = \"android99-9.9\"",
    );
    edit(
        &root.join("profiles/gki-android14-6.1.toml"),
        "name = \"gki-android14-6.1\"",
        "name = \"other\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains("does not exist") && err.contains("must equal"),
        "{err}"
    );
}

#[test]
fn components_must_exist_in_toolchains() {
    let root = temp_project("components");
    edit(
        &root.join("sources/android14-6.1.toml"),
        "  \"host-sysroot\",\n]",
        "  \"host-sysroot\",\n  \"ndk\",\n]",
    );
    let err = load_error(&root);
    assert!(
        err.contains("\"ndk\" is not defined in toolchains.toml"),
        "{err}"
    );
}

#[test]
fn kmi_stg_defaults_to_the_android_directory_and_must_be_relative() {
    let root = temp_project("kmi-stg");
    let project = Project::load(&root).unwrap();
    assert_eq!(
        project.sources["android15-6.6"].kmi.stg,
        "android/abi_gki_aarch64.stg"
    );
    edit(
        &root.join("sources/android15-6.6.toml"),
        "[kmi]\n",
        "[kmi]\nstg = \"/abs/abi.stg\"\n",
    );
    let err = load_error(&root);
    assert!(err.contains("kmi.stg must be a relative path"), "{err}");
}

#[test]
fn signing_key_name_must_be_a_plain_name() {
    let root = temp_project("signing-key");
    edit(
        &root.join("sources/android14-6.1.toml"),
        "[build]\n",
        "[build]\nsigning_key = \"../escape\"\n",
    );
    let err = load_error(&root);
    assert!(err.contains("build.signing_key"), "{err}");
}

#[test]
fn invalid_values_are_rejected() {
    let root = temp_project("invalid-values");
    edit(
        &root.join("sources/android14-6.1.toml"),
        "generation = 11",
        "generation = \"latest\"",
    );
    edit(
        &root.join("sources/android15-6.6.toml"),
        "clang = \"r510928\"",
        "clang = \"clang-17\"",
    );
    let err = load_error(&root);
    assert!(err.contains("\"tree\""), "{err}");
    assert!(err.contains("invalid clang version"), "{err}");
}

#[test]
fn manifest_projects_must_include_kernel_project() {
    let root = temp_project("manifest-projects");
    edit(
        &root.join("sources/oneplus-sm8650-android14-6.1.toml"),
        "  \"android_kernel_common_oneplus_sm8650\",\n",
        "",
    );
    let err = load_error(&root);
    assert!(err.contains("must include the kernel project"), "{err}");
}

#[test]
fn repos_kind_schema() {
    let root = temp_project("repos-kind");
    let base = fs::read_to_string(root.join("sources/oneplus-sm8650-android14-6.1.toml")).unwrap();
    let start = base.find("[repo]").unwrap();
    let end = base.find("[layout]").unwrap();
    let repos = r#"[repo]
kind = "repos"
symlinks = "prune"

[[repo.projects]]
url = "https://github.com/realme-kernel-opensource/common"
revision = "android14-6.1"
path = "kernel_platform/common"

[[repo.projects]]
url = "https://github.com/realme-kernel-opensource/vendor"
revision = "0123456789abcdef0123456789abcdef01234567"
path = "vendor"

"#;
    let text = format!("{}{repos}{}", &base[..start], &base[end..])
        .replace("oneplus-sm8650-android14-6.1", "realme-test");
    let path = root.join("sources/realme-test.toml");
    fs::write(&path, &text).unwrap();
    let project = Project::load(&root).unwrap();
    assert!(matches!(
        project.sources["realme-test"].repo,
        Repo::Repos { ref projects, .. } if projects.len() == 2
    ));

    fs::write(
        &path,
        text.replacen("path = \"vendor\"", "path = \"vendor\"\nbranch = \"x\"", 1),
    )
    .unwrap();
    assert!(load_error(&root).contains("branch"));

    fs::write(&path, &text).unwrap();
    edit(
        &path,
        "kernel_dir = \"kernel_platform/common\"",
        "kernel_dir = \"elsewhere\"",
    );
    assert!(load_error(&root).contains("not inside any repo.projects path"));
}

#[test]
fn release_lines_are_independent() {
    let root = temp_project("release-lines");
    fs::write(root.join("releases/gki/2026.10.1.toml"), "").unwrap();
    fs::write(root.join("releases/gki/2026.10.2-beta.1.toml"), "").unwrap();
    fs::write(root.join("releases/ogki/2026.09.3.toml"), "").unwrap();
    let project = Project::load(&root).unwrap();
    let date: Date = "2026-10-23".parse().unwrap();

    let gki = version::read_releases(&project.releases_dir(Flavor::Gki)).unwrap();
    assert_eq!(
        version::next_version(&gki, Channel::Stable, date).to_string(),
        "2026.10.2"
    );
    assert_eq!(
        version::next_version(&gki, Channel::Beta, date).to_string(),
        "2026.10.2-beta.2"
    );

    let ogki = version::read_releases(&project.releases_dir(Flavor::Ogki)).unwrap();
    assert_eq!(
        version::next_version(&ogki, Channel::Stable, date).to_string(),
        "2026.10.1"
    );
    assert_eq!(
        version::next_version(&ogki, Channel::Beta, date).to_string(),
        "2026.10.1-beta.1"
    );

    fs::write(root.join("releases/ogki/latest.toml"), "").unwrap();
    assert!(version::read_releases(&project.releases_dir(Flavor::Ogki)).is_err());
}

#[test]
fn storage_driver_defaults_to_overlay_and_accepts_vfs() {
    use lunar_core::config::StorageDriver;

    let project = Project::load(&fixture_project()).unwrap();
    assert_eq!(
        project.config.container.storage_driver,
        StorageDriver::Overlay
    );

    let root = temp_project("storage-driver-default");
    edit(
        &root.join("lunar.toml"),
        "storage_driver = \"overlay\"\n",
        "",
    );
    let project = Project::load(&root).unwrap();
    assert_eq!(
        project.config.container.storage_driver,
        StorageDriver::Overlay
    );

    let root = temp_project("storage-driver-vfs");
    edit(
        &root.join("lunar.toml"),
        "storage_driver = \"overlay\"",
        "storage_driver = \"vfs\"",
    );
    let project = Project::load(&root).unwrap();
    assert_eq!(project.config.container.storage_driver, StorageDriver::Vfs);
    assert_eq!(project.config.container.storage_driver.as_str(), "vfs");
}

#[test]
fn invalid_storage_driver_and_unknown_container_keys_are_rejected() {
    let root = temp_project("storage-driver-invalid");
    edit(
        &root.join("lunar.toml"),
        "storage_driver = \"overlay\"",
        "storage_driver = \"btrfs\"",
    );
    let err = load_error(&root);
    assert!(err.contains("lunar.toml") && err.contains("btrfs"), "{err}");

    let root = temp_project("container-unknown-key");
    edit(
        &root.join("lunar.toml"),
        "storage_driver = \"overlay\"",
        "storage_driver = \"overlay\"\nruntime = \"crun\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains("unknown field") && err.contains("runtime"),
        "{err}"
    );
}

#[test]
fn container_image_must_be_a_plain_name() {
    let root = temp_project("container-image-name");
    edit(
        &root.join("lunar.toml"),
        "image = \"lunar-build-env\"",
        "image = \"docker.io/library/debian:stable\"",
    );
    let err = load_error(&root);
    assert!(err.contains("container.image"), "{err}");
}

#[test]
fn vendor_list_is_required_and_validated() {
    use lunar_core::config::{FeatureMode, FeatureRef};

    let project = Project::load(&fixture_project()).unwrap();
    assert!(project.config.general.generate_modinfo);
    let lunar = project.config.lunar_vendor();
    assert_eq!(
        lunar.url,
        "git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git"
    );
    assert_eq!(lunar.local, "../../../../lunarkernel_vendor_oss");
    let profile = &project.profiles["gki-android14-6.1"];
    assert_eq!(
        *profile.features,
        [
            FeatureRef {
                name: "core/hooks".to_string(),
                mode: FeatureMode::Builtin
            },
            FeatureRef {
                name: "core/info".to_string(),
                mode: FeatureMode::Builtin
            }
        ]
    );

    let root = temp_project("vendor-missing");
    let entry = &vendor_array(&root);
    edit(&root.join("lunar.toml"), entry, "");
    assert!(load_error(&root).contains("lunar.toml: vendor is missing"));

    let root = temp_project("vendor-invalid");
    edit(
        &root.join("lunar.toml"),
        "url = \"git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git\"",
        "url = \"vendor\"",
    );
    edit(
        &root.join("lunar.toml"),
        "local = \"../../../../lunarkernel_vendor_oss\"",
        "local = \"/abs/vendor\"",
    );
    let err = load_error(&root);
    assert!(err.contains("vendor lunar: url"), "{err}");
    assert!(err.contains("vendor lunar: local"), "{err}");
    edit(
        &root.join("lunar.toml"),
        "local = \"/abs/vendor\"",
        "local = \"v\",\n    branch = \"x\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains("unknown field") && err.contains("branch"),
        "{err}"
    );

    // The lunar vendor is required; another vendor without ref is a vendor
    // without features, which is no stand-in for it.
    let root = temp_project("vendor-other-id");
    edit(&root.join("lunar.toml"), entry, "");
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        format!("vendor = [{{ id = \"qcom\", local = \"q\", url = \"https://e.com/q\" }}]\n{text}"),
    )
    .unwrap();
    let err = load_error(&root);
    assert!(err.contains("vendor is missing"), "{err}");
    assert!(!err.contains("vendor qcom:"), "{err}");
    let root = temp_project("vendor-twice");
    let twice = entry.replace("  },\n]\n", "  },\n\n  {\n    id = \"lunar\",\n    local = \"l\",\n    url = \"https://e.com/v\",\n  },\n]\n");
    edit(&root.join("lunar.toml"), entry, &twice);
    let err = load_error(&root);
    assert!(err.contains("vendor lunar: listed more than once"), "{err}");
}

#[test]
fn the_old_vendor_table_is_rejected_with_the_new_text() {
    let entry = "vendor = [\n  {\n    id = \"lunar\",\n    local = \"../lunarkernel_vendor_oss\",\n    url = \"git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git\",\n  },\n]\n";
    let root = temp_project("vendor-table");
    edit(&root.join("lunar.toml"), &vendor_array(&root), "");
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        format!("{text}\n[vendor]\ngenerate_modinfo = true\nlocal = \"../lunarkernel_vendor_oss\"\nrepo = \"git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git\"\n"),
    )
    .unwrap();
    let err = Project::load(&root).unwrap_err();
    assert_eq!(err.details.code, Some("config.vendor_table"));
    let message = err.to_string();
    assert!(message.contains(entry), "{message}");
    assert!(
        message.contains("move generate_modinfo = true into [general]"),
        "{message}"
    );
}

#[test]
fn profile_features_accept_names_and_tables() {
    use lunar_core::config::{FeatureMode, FeatureRef};

    let root = temp_project("profile-features");
    let path = root.join("profiles/gki-android14-6.1.toml");
    edit(
        &path,
        "features = [\n  \"core/hooks\",\n  \"core/info\",\n]",
        "features = [\"core/hooks\", { name = \"lunar_info\", mode = \"module\" }, { name = \"x\" }, \"drivers/block/zram/tiered\"]",
    );
    let project = Project::load(&root).unwrap();
    let features = &project.profiles["gki-android14-6.1"].features;
    assert_eq!(features[0].mode, FeatureMode::Builtin);
    assert_eq!(
        features[1],
        FeatureRef {
            name: "lunar_info".to_string(),
            mode: FeatureMode::Module
        }
    );
    assert_eq!(features[2].mode, FeatureMode::Builtin);
    assert_eq!(features[3].name, "drivers/block/zram/tiered");

    edit(
        &path,
        "{ name = \"x\" }",
        "{ name = \"x\", colour = 1 }, \"core/hooks\", \"bad name\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains("unknown field") && err.contains("colour"),
        "{err}"
    );

    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace(", { name = \"x\", colour = 1 }", ""),
    )
    .unwrap();
    let err = load_error(&root);
    assert!(err.contains("listed more than once"), "{err}");
    assert!(err.contains("\"bad name\" is not a feature ID"), "{err}");

    edit(
        &path,
        "{ name = \"lunar_info\", mode = \"module\" }",
        "{ name = \"lunar_info\", mode = \"static\" }",
    );
    assert!(load_error(&root).contains("static"));
}

#[test]
fn the_modules_table_is_checked_against_the_keys_of_the_blocklist_plugin() {
    // lunar reads the [modules] table no more: the vendor's module
    // blocklist plugin registers its keys and their item types.
    let root = temp_project("profile-modules");
    let path = root.join("profiles/gki-android14-6.1.toml");
    let index = lunar_core::build::index::VendorIndex::from_dir(
        &workspace().join("tests/fixtures/vendor-v2"),
    )
    .unwrap();
    let check = |root: &Path| {
        let project = Project::load(root).unwrap();
        let registry = lunar_core::plugin::keys::Registry::for_build(&project, &index).unwrap();
        let mut profile = project.profiles["gki-android14-6.1"].clone();
        lunar_core::plugin::keys::check_profile_with(&mut profile, &registry)
            .map(|()| profile)
            .map_err(|err| err.to_string())
    };
    edit(
        &path,
        "block_lists = [\"qcom-debug\"]",
        "block = [\"rdbg\", \"a-b\"]\nblock_lists = [\"qcom-debug\", \"other\"]",
    );
    let profile = check(&root).unwrap();
    assert!(profile.checked_keys().is_ok());

    edit(
        &path,
        "block = [\"rdbg\", \"a-b\"]",
        "block = [\"bad name\", \"x.ko\"]",
    );
    let err = check(&root).unwrap_err();
    assert!(err.contains("modules.block"), "{err}");
    assert!(err.contains("bad name"), "{err}");

    edit(&path, "block = [\"bad name\", \"x.ko\"]\n", "");
    edit(&path, "[modules]\n", "[modules]\ncolour = 1\n");
    let err = check(&root).unwrap_err();
    assert!(err.contains("modules.colour"), "{err}");
}

#[test]
fn jobs_default_to_auto_and_resolve_to_half_of_the_cores_outside_ci() {
    let project = Project::load(&fixture_project()).unwrap();
    assert_eq!(project.config.general.jobs, Jobs::Auto);
    assert_eq!(Jobs::Auto.resolve(8, false), 4);
    assert_eq!(Jobs::Auto.resolve(8, true), 8);
    assert_eq!(Jobs::Auto.resolve(1, false), 1);
    assert_eq!(Jobs::Auto.resolve(7, false), 3);
    assert_eq!(Jobs::Half.resolve(16, true), 8);
    assert_eq!(Jobs::All.resolve(12, false), 12);
    assert_eq!(Jobs::Count(3).resolve(64, true), 3);
}

#[test]
fn jobs_accept_numbers_and_names() {
    assert_eq!(Jobs::parse("auto"), Ok(Jobs::Auto));
    assert_eq!(Jobs::parse("half"), Ok(Jobs::Half));
    assert_eq!(Jobs::parse("all"), Ok(Jobs::All));
    assert_eq!(Jobs::parse("0"), Ok(Jobs::All));
    assert_eq!(Jobs::parse("6"), Ok(Jobs::Count(6)));
    assert!(Jobs::parse("-1").is_err());
    assert!(Jobs::parse("most").is_err());
    for (value, expected) in [
        ("\"half\"", Jobs::Half),
        ("0", Jobs::All),
        ("6", Jobs::Count(6)),
    ] {
        let root = temp_project(&format!("jobs-{}", value.trim_matches('"')));
        edit(
            &root.join("lunar.toml"),
            "jobs = \"auto\"",
            &format!("jobs = {value}"),
        );
        assert_eq!(Project::load(&root).unwrap().config.general.jobs, expected);
    }
    let root = temp_project("jobs-bad");
    edit(
        &root.join("lunar.toml"),
        "jobs = \"auto\"",
        "jobs = \"most\"",
    );
    let err = load_error(&root);
    assert!(err.contains("jobs"), "{err}");
}

/// The names and modes of a feature list, sorted by name.
fn names_and_modes<'a>(
    features: impl Iterator<Item = (&'a str, FeatureMode)>,
) -> Vec<(&'a str, FeatureMode)> {
    let mut list: Vec<_> = features.collect();
    list.sort_by(|a, b| a.0.cmp(b.0));
    list
}

#[test]
fn the_device_descriptions_hold_the_features_of_the_xiaomi_profiles() {
    let project = Project::load(&fixture_project()).unwrap();
    assert_eq!(
        project.devices.devices.keys().collect::<Vec<_>>(),
        ["aurora", "popsicle"]
    );
    for (device, branch, profile) in [
        ("aurora", "android14-6.1", "gki-android14-6.1-xiaomi"),
        ("popsicle", "android16-6.12", "gki-android16-6.12-xiaomi"),
        ("aurora", "android17-6.18", "gki-android17-6.18-aurora-walt"),
    ] {
        let resolved = project
            .devices
            .resolve(device, branch, None, &|_| None, &names_as_written)
            .unwrap();
        let profile = project.profile(profile).unwrap();
        assert!(profile.device.is_none(), "{}", profile.name);
        // The board layers write tables, so the merge lists the features in
        // ID order; planning sorts them by their relations afterwards.
        let names: Vec<&str> = resolved.features.iter().map(|f| f.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "{device}");
        assert_eq!(
            names_and_modes(resolved.features.iter().map(|f| (f.name.as_str(), f.mode))),
            names_and_modes(profile.features.iter().map(|f| (f.name.as_str(), f.mode))),
            "{device} {branch}"
        );
        assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        assert!(resolved.defconfig.is_empty());
        assert_eq!(resolved.source, profile.source);
        // The SoC's qcom-debug list, a key of the vendor's module blocklist
        // plugin, applies to every branch of the device.
        let layers = project.devices.layer_keys(&project.devices.devices[device]);
        let lists: Vec<String> = layers
            .iter()
            .filter_map(|layer| layer.written.tables.get("modules"))
            .filter_map(|table| table.get("block_lists"))
            .map(|value| value.get_ref().to_string())
            .collect();
        assert_eq!(lists, ["[\"qcom-debug\"]"], "{device}");
    }
}

#[test]
fn the_aurora_6_18_profile_takes_everything_from_the_board_files() {
    let project = Project::load(&fixture_project()).unwrap();
    let profile = project.profile("aurora-android17-6.18").unwrap();
    assert!(profile.features.iter().next().is_none());
    assert!(profile.config.is_empty() && profile.defconfig.is_empty());
    let walt = project.profile("gki-android17-6.18-aurora-walt").unwrap();
    let (effective, resolved) = project
        .effective_profile("aurora-android17-6.18", &names_as_written)
        .unwrap();
    let resolved = resolved.unwrap();
    assert_eq!(
        (resolved.device.as_str(), resolved.branch.as_str()),
        ("aurora", "android17-6.18")
    );
    assert_eq!(effective.source, walt.source);
    assert_eq!(effective.tag, walt.tag);
    assert_eq!(
        names_and_modes(effective.features.iter().map(|f| (f.name.as_str(), f.mode))),
        names_and_modes(walt.features.iter().map(|f| (f.name.as_str(), f.mode))),
    );
    // The stock file gives WALT the task_struct size it needs.
    let cmdline: Vec<String> = resolved.layer_cmdline.iter().map(|a| a.render()).collect();
    assert_eq!(cmdline, ["android_arch_task_struct_size=1024"]);
}

/// The kernel symbol of each feature option the aurora 6.18 board files
/// set, as the feature's `config.toml` in the vendor repository names it;
/// `gki-android17-6.18-aurora-walt` writes these symbols in its
/// `[defconfig]` instead. The vendor side of this table is not read here:
/// the plan comparison of the two profiles covers it.
const AURORA_6_18_OPTION_SYMBOLS: &[(&str, &str, &str)] = &[
    (
        "backport/block/block_fixes",
        "enable",
        "LUNAR_BACKPORT_BLOCK_BLOCK_FIXES",
    ),
    (
        "backport/block/cve_fixes",
        "enable",
        "LUNAR_BACKPORT_BLOCK_CVE_FIXES",
    ),
    (
        "backport/fs/erofs_fixes",
        "enable",
        "LUNAR_BACKPORT_FS_EROFS_FIXES",
    ),
    (
        "backport/fs/f2fs_fixes",
        "enable",
        "LUNAR_BACKPORT_FS_F2FS_FIXES",
    ),
    (
        "backport/kernel/lock_fixes",
        "enable",
        "LUNAR_BACKPORT_KERNEL_LOCK_FIXES",
    ),
    (
        "backport/kernel/sched_fixes",
        "enable",
        "LUNAR_BACKPORT_KERNEL_SCHED_FIXES",
    ),
    (
        "sched/walt",
        "legacy_nodes",
        "LUNAR_SCHED_WALT_LEGACY_NODES",
    ),
    (
        "backport/mm/uabi_fixes",
        "enable",
        "LUNAR_BACKPORT_MM_UABI_FIXES",
    ),
    (
        "oems/xiaomi/mm/kshrink_slabd",
        "policy_affinity",
        "LUNAR_XIAOMI_MM_KSHRINK_SLABD_POLICY_AFFINITY",
    ),
    (
        "rust/lunar",
        "affinity_snapshot",
        "LUNAR_RUST_LUNAR_AFFINITY_SNAPSHOT",
    ),
    ("rust/lunar", "bus_io", "LUNAR_RUST_LUNAR_BUS_IO"),
    ("rust/lunar", "device_io", "LUNAR_RUST_LUNAR_DEVICE_IO"),
    ("rust/lunar", "network", "LUNAR_RUST_LUNAR_NETWORK"),
];

#[test]
fn the_aurora_6_18_board_files_give_the_features_the_config_of_the_walt_profile() {
    let project = Project::load(&fixture_project()).unwrap();
    let walt = project.profile("gki-android17-6.18-aurora-walt").unwrap();
    let (effective, resolved) = project
        .effective_profile("aurora-android17-6.18", &names_as_written)
        .unwrap();
    let resolved = resolved.unwrap();
    let mut from_boards = std::collections::BTreeMap::new();
    for entry in effective.features.entries() {
        for setting in &entry.config {
            let symbol = AURORA_6_18_OPTION_SYMBOLS
                .iter()
                .find(|(id, option, _)| *id == entry.name && *option == setting.key)
                .map(|(_, _, symbol)| *symbol)
                .unwrap_or_else(|| panic!("no symbol for {}.{}", entry.name, setting.key));
            let value = match &setting.value {
                toml::Value::Boolean(true) => "y".to_string(),
                toml::Value::Boolean(false) => "n".to_string(),
                other => other.to_string(),
            };
            assert!(
                from_boards.insert(symbol.to_string(), value).is_none(),
                "{symbol}"
            );
        }
    }
    // The board layers' defconfig (the profile writes none), which the build
    // appends as the profile's layer config lines.
    for value in &resolved.defconfig {
        assert!(
            from_boards
                .insert(value.symbol.clone(), value.value.clone())
                .is_none(),
            "{}",
            value.symbol
        );
    }
    // The walt profile's other values: the local initramfs lines, and the
    // enable symbol of kshrink_slabd, which the board files give as its
    // module mode.
    let from_walt: std::collections::BTreeMap<String, String> = walt
        .defconfig
        .iter()
        .filter(|(symbol, _)| {
            !symbol.starts_with("INITRAMFS_") && *symbol != "LUNAR_XIAOMI_MM_KSHRINK_SLABD"
        })
        .map(|(symbol, value)| (symbol.clone(), value.get_ref().clone()))
        .collect();
    assert_eq!(from_boards, from_walt);
    assert_eq!(
        walt.defconfig["LUNAR_XIAOMI_MM_KSHRINK_SLABD"].get_ref(),
        "m"
    );
    let kshrink = effective
        .features
        .entries()
        .iter()
        .find(|f| f.name == "oems/xiaomi/mm/kshrink_slabd")
        .unwrap();
    assert_eq!(kshrink.mode, Some(FeatureMode::Module));
}

/// The values of the keys of the fixture's module blocklist plugin that
/// `profile` writes or takes from its board files, checked against it.
fn module_keys(
    project: &Project,
    mut profile: lunar_core::config::Profile,
) -> Vec<(String, lunar_core::plugin::keys::KeyValue)> {
    let index = lunar_core::build::index::VendorIndex::from_dir(
        &workspace().join("tests/fixtures/vendor-v2"),
    )
    .unwrap();
    let registry = lunar_core::plugin::keys::Registry::for_build(project, &index).unwrap();
    lunar_core::plugin::keys::check_profile_with(&mut profile, &registry).unwrap();
    profile
        .checked_keys()
        .unwrap()
        .values
        .iter()
        .filter(|value| value.key.starts_with("modules."))
        .map(|value| (value.key.clone(), value.value.clone()))
        .collect()
}

#[test]
fn naming_the_device_in_a_xiaomi_profile_keeps_its_features_config_and_lists() {
    for (device, stock, name) in [
        ("aurora", "OS3.0.305.0.WNACNXM", "gki-android14-6.1-xiaomi"),
        (
            "popsicle",
            "OS4.0.0.44.XPBCNXM",
            "gki-android16-6.12-xiaomi",
        ),
    ] {
        let before = Project::load(&fixture_project()).unwrap();
        let (plain, none) = before.effective_profile(name, &names_as_written).unwrap();
        assert!(none.is_none());
        let root = temp_project(&format!("device-{device}"));
        let file = root.join(format!("profiles/{name}.toml"));
        edit(
            &file,
            &format!("name = \"{name}\"\n"),
            &format!("name = \"{name}\"\ndevice = \"{device}\"\nstock = \"{stock}\"\n"),
        );
        let after = Project::load(&root).unwrap();
        let (effective, resolved) = after.effective_profile(name, &names_as_written).unwrap();
        assert_eq!(resolved.unwrap().device, device);
        // The same features and modes; the order is the device merge's (ID
        // order before the relations sort).
        assert_eq!(
            names_and_modes(effective.features.iter().map(|f| (f.name.as_str(), f.mode))),
            names_and_modes(plain.features.iter().map(|f| (f.name.as_str(), f.mode))),
            "{name}"
        );
        assert_eq!(effective.config, plain.config, "{name}");
        assert_eq!(
            module_keys(&after, effective),
            module_keys(&before, plain),
            "{name}"
        );
    }
}

#[test]
fn a_profile_device_must_have_a_branch_for_its_source() {
    let root = temp_project("device-mismatch");
    edit(
        &root.join("profiles/gki-android16-6.12-xiaomi.toml"),
        "name = \"gki-android16-6.12-xiaomi\"\n",
        "name = \"gki-android16-6.12-xiaomi\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\n",
    );
    let error = load_error(&root);
    assert!(
        error.contains("profiles/gki-android16-6.12-xiaomi.toml: source \"android16-6.12\" does not match device aurora"),
        "{error}"
    );
}

#[test]
fn device_gaps_picks_the_profile_that_names_the_device() {
    use lunar_core::device::gaps::profile_layer;
    let root = temp_project("gaps-profile");
    let project = Project::load(&root).unwrap();
    let (none, note) = profile_layer(&project, "aurora", "android14-6.1", None).unwrap();
    assert!(none.is_none());
    assert_eq!(
        note,
        "no profile in profiles/ names device aurora with source android14-6.1"
    );
    let err = profile_layer(
        &project,
        "aurora",
        "android14-6.1",
        Some("gki-android14-6.1-xiaomi"),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("profile gki-android14-6.1-xiaomi does not name device aurora"),
        "{err}"
    );

    let file = root.join("profiles/gki-android14-6.1-xiaomi.toml");
    edit(
        &file,
        "name = \"gki-android14-6.1-xiaomi\"\n",
        "name = \"gki-android14-6.1-xiaomi\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\n",
    );
    let project = Project::load(&root).unwrap();
    let (found, note) = profile_layer(&project, "aurora", "android14-6.1", None).unwrap();
    assert_eq!(found.unwrap().name, "gki-android14-6.1-xiaomi");
    assert!(note.starts_with("the only profile"), "{note}");

    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("name = \"gki-android14-6.1-xiaomi\""));
    fs::write(
        root.join("profiles/second.toml"),
        text.replace("name = \"gki-android14-6.1-xiaomi\"", "name = \"second\""),
    )
    .unwrap();
    let project = Project::load(&root).unwrap();
    let (none, note) = profile_layer(&project, "aurora", "android14-6.1", None).unwrap();
    assert!(none.is_none());
    assert!(note.contains("gki-android14-6.1-xiaomi, second"), "{note}");
    let (chosen, _) = profile_layer(&project, "aurora", "android14-6.1", Some("second")).unwrap();
    assert_eq!(chosen.unwrap().name, "second");
}

/// A feature in a synthetic vendor working tree.
fn vendor_feature(dir: &Path, name: &str, modes: &str, extra: &str) {
    let feature = dir.join(name);
    fs::create_dir_all(&feature).unwrap();
    fs::write(
        feature.join("manifest.toml"),
        format!("name = \"{name}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}\n[origin]\nkind = \"original\"\n[support]\nmodes = {modes}\nbranches = [\"*\"]\n[preset]\nenable = true\n"),
    )
    .unwrap();
    fs::write(feature.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(feature.join("config.toml"), "[enable]\n").unwrap();
    fs::write(feature.join("build.toml"), "").unwrap();
}

#[test]
fn a_profile_with_device_builds_from_the_merged_layers() {
    use lunar_core::build::index::VendorIndex;
    use lunar_core::build::staged::StagedView;
    use lunar_core::build::vendor::{RepoRecord, Staged, VendorRecord};
    use lunar_core::build::{build_profile, profile_fragments, resolve_features};
    use lunar_core::config::FeatureMode;
    use std::collections::BTreeMap;

    let root = temp_project("device-build");
    edit(
        &root.join("boards/device/aurora/device.toml"),
        "defconfig = {},",
        "defconfig = { DEVICE_SYM = \"y\" },",
    );
    fs::write(
        root.join("profiles/guard.toml"),
        "name = \"guard\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\n\
         features = [{ name = \"core/info\", mode = \"module\" }, \"extra\"]\n\
         exclude = [\"lunar_xiaomi_zram_extm\"]\nconfig = [\"CONFIG_PROFILE_SYM=y\"]\n",
    )
    .unwrap();
    // Keys of plugins need the index to be checked: the profile without
    // device below writes none.
    edit(
        &root.join("profiles/gki-android14-6.1-xiaomi.toml"),
        "[modules]\nblock_lists = [\"qcom-debug\"]\n",
        "",
    );
    // The vendor working tree's hook plugins run at the `sandbox` level
    // that the fixture's trust.toml gives the vendor's repository.
    fs::copy(
        fixture_project().join("trust.toml"),
        root.join("trust.toml"),
    )
    .unwrap();
    let project = Project::load(&root).unwrap();

    let vendor = root.join("vendor");
    let both = "[\"builtin\", \"module\"]";
    for name in ["core/hooks", "extra"] {
        vendor_feature(&vendor, name, both, "");
    }
    // The profile below excludes extm by its old name.
    vendor_feature(&vendor, "core/info", both, "aliases = [\"lunar_info\"]\n");
    vendor_feature(
        &vendor,
        "oems/xiaomi/mm/zram/extm",
        both,
        "aliases = [\"lunar_xiaomi_zram_extm\"]\n",
    );
    let provider = vendor.join("core/blocklist");
    fs::create_dir_all(&provider).unwrap();
    fs::write(provider.join("manifest.toml"), "name = \"Blocklist\"\nplugin = \"module-blocklist\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n").unwrap();
    fs::write(provider.join("config.toml"), "[names]\ntype = \"string\"\n").unwrap();
    fs::write(
        provider.join("README.md"),
        "# Blocklist\n\nBlock stock modules.\n",
    )
    .unwrap();
    fs::write(provider.join("build.toml"), "").unwrap();
    fs::create_dir_all(vendor.join("blocklists")).unwrap();
    fs::write(
        vendor.join("blocklists/qcom-debug.toml"),
        "description = \"d\"\nmodules = [\"rdbg\"]\n",
    )
    .unwrap();
    // The vendor's module blocklist plugin reads the SoC's list.
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    fs::copy(fixture.join("vendor.toml"), vendor.join("vendor.toml")).unwrap();
    copy_dir(
        &fixture.join("plugins/module-blocklist"),
        &vendor.join("plugins/module-blocklist"),
    );
    if !bwrap_or_skip("a_profile_with_device_builds_from_the_merged_layers") {
        return;
    }
    let home = lunar_core::infra::home::Home::new(root.join("home"));

    let (profile, device, index) =
        build_profile(&project, "guard", &mut || VendorIndex::from_dir(&vendor)).unwrap();
    assert_eq!(device.unwrap().device, "aurora");
    let mut index = index;
    assert!(index.is_some(), "a profile with device loads the index");
    let resolved = resolve_features(
        &profile,
        project.source("android14-6.1").unwrap(),
        &[],
        false,
        &mut lunar_core::plugin::hook::BuildHooks::of_project(&project, &home),
        &mut || Ok(index.take().expect("the index is loaded once")),
        &mut |index, _| {
            Ok(Staged {
                view: StagedView::of(index, |_| vendor.clone()),
                records: vec![RepoRecord {
                    id: "lunar".to_string(),
                    record: VendorRecord {
                        repo: "r".to_string(),
                        commit: None,
                        dirty: true,
                        path: None,
                        head: None,
                        tag: None,
                    },
                }],
            })
        },
    )
    .unwrap()
    .unwrap();
    let planned: Vec<(&str, FeatureMode)> = resolved
        .planned
        .iter()
        .map(|f| (f.spec.name.as_str(), f.mode))
        .collect();
    // Device layers first, the profile's mode for core/info, the profile's
    // exclude applied (also by alias), the SoC's block
    // list adds the blocklist feature, at the front.
    assert_eq!(
        planned,
        [
            ("core/blocklist", FeatureMode::Builtin),
            ("core/hooks", FeatureMode::Builtin),
            ("core/info", FeatureMode::Module),
            ("extra", FeatureMode::Builtin),
        ]
    );
    assert_eq!(resolved.not_loaded.names, ["rdbg"]);
    let fragments = profile_fragments(&project, &profile, &BTreeMap::new()).unwrap();
    let inline = fragments
        .iter()
        .find(|f| f.name == "profile-inline")
        .unwrap();
    assert_eq!(inline.text, "CONFIG_PROFILE_SYM=y\nCONFIG_DEVICE_SYM=y\n");
    // A failed .config assertion names where the value is written.
    assert_eq!(inline.origins["CONFIG_PROFILE_SYM"], "profiles/guard.toml");
    let device_text = fs::read_to_string(root.join("boards/device/aurora/device.toml")).unwrap();
    let device_line = device_text
        .lines()
        .position(|l| l.contains("DEVICE_SYM"))
        .unwrap()
        + 1;
    assert_eq!(
        inline.origins["CONFIG_DEVICE_SYM"],
        format!("boards/device/aurora/device.toml:{device_line}")
    );

    // A profile without device is returned as written, without the index.
    let (plain, none, index) = build_profile(&project, "gki-android14-6.1-xiaomi", &mut || {
        panic!("a profile without device does not load the index")
    })
    .unwrap();
    assert!(none.is_none() && index.is_none());
    let written = project.profile("gki-android14-6.1-xiaomi").unwrap();
    assert_eq!(plain.features, written.features);
    assert_eq!(plain.config, written.config);
}

#[test]
fn toolchain_subdir_overrides_are_validated() {
    let root = temp_project("subdirs-unknown-component");
    edit(
        &root.join("sources/android17-6.18.toml"),
        "  kernel-build-tools = ",
        "  pahole-tools = ",
    );
    let err = load_error(&root);
    assert!(
        err.contains("toolchain.subdirs key \"pahole-tools\" is not in toolchain.components"),
        "{err}"
    );

    let root = temp_project("subdirs-absolute");
    edit(
        &root.join("sources/android17-6.18.toml"),
        "\"linux_musl-x86\"",
        "\"/linux_musl-x86\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains(
            "toolchain.subdirs.kernel-build-tools \"/linux_musl-x86\" must be a relative path"
        ),
        "{err}"
    );

    let root = temp_project("subdirs-parent");
    edit(
        &root.join("sources/android17-6.18.toml"),
        "\"linux_musl-x86\"",
        "\"../linux_musl-x86\"",
    );
    assert!(load_error(&root).contains("must be a relative path"));
}

#[test]
fn board_problems_are_e_board_errors() {
    let code = |root: &Path| Project::load(root).unwrap_err().details.code;

    let root = temp_project("board-legacy");
    fs::create_dir_all(root.join("devices")).unwrap();
    fs::write(root.join("devices/aurora.toml"), "id = \"aurora\"\n").unwrap();
    let err = Project::load(&root).unwrap_err();
    assert_eq!(err.details.code, Some("E-BOARD"));
    assert_eq!(
        err.problems,
        [
            "devices/aurora.toml: a file of the old board layout; move it to boards/device/aurora/device.toml"
        ]
    );
    assert!(err.details.hint.is_some());
    assert_eq!(err.details.next, ["lunar device list"]);

    let root = temp_project("board-profile-device-only");
    let file = root.join("profiles/gki-android14-6.1-xiaomi.toml");
    edit(
        &file,
        "name = \"gki-android14-6.1-xiaomi\"\n",
        "name = \"gki-android14-6.1-xiaomi\"\ndevice = \"aurora\"\n",
    );
    assert_eq!(code(&root), Some("E-BOARD"));
    assert!(
        load_error(&root).contains(
            "profiles/gki-android14-6.1-xiaomi.toml: device needs stock: name the stock firmware the build is for"
        ),
        "{}",
        load_error(&root)
    );

    let root = temp_project("board-missing-os");
    fs::remove_file(root.join("boards/oem/xiaomi/os/hyperos3.toml")).unwrap();
    assert_eq!(code(&root), Some("E-BOARD"));
    assert!(
        load_error(&root).contains(
            "boards/device/aurora/stock/OS3.0.305.0.WNACNXM.toml: os \"hyperos3\" does not exist"
        ),
        "{}",
        load_error(&root)
    );

    let root = temp_project("board-disallowed-key");
    edit(
        &root.join("boards/device/popsicle/device.toml"),
        "  status = \"supported\",\n",
        "  module_sets = [\"popsicle-x\"],\n  status = \"supported\",\n",
    );
    assert_eq!(code(&root), Some("E-BOARD"));

    // Other problems keep their code.
    let root = temp_project("board-other-problem");
    edit(
        &root.join("boards/device/popsicle/device.toml"),
        "\"core/hooks\" = {},",
        "\"Core/Hooks\" = {},",
    );
    assert_eq!(code(&root), Some("config.invalid"));
}

#[test]
fn a_fragment_file_of_a_profile_names_each_line_as_the_origin() {
    let root = temp_project("profile-fragment-origin");
    fs::write(
        root.join("profiles/p-file.toml"),
        "name = \"p-file\"\nsource = \"android16-6.12\"\nconfig = [\n  \"fragments/extra.config\",\n  \"CONFIG_LUNAR_INLINE=y\",\n]\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("fragments")).unwrap();
    fs::write(
        root.join("fragments/extra.config"),
        "# extra\nCONFIG_LUNAR_FILE=y\n# CONFIG_LUNAR_OFF is not set\n",
    )
    .unwrap();
    let project = Project::load(&root).unwrap();
    let fragments = lunar_core::build::profile_fragments(
        &project,
        &project.profiles["p-file"],
        &Default::default(),
    )
    .unwrap();
    let file = fragments.iter().find(|f| f.name == "profile-1").unwrap();
    assert_eq!(
        file.origins["CONFIG_LUNAR_FILE"],
        "fragments/extra.config:2"
    );
    assert_eq!(file.origins["CONFIG_LUNAR_OFF"], "fragments/extra.config:3");
    // A CONFIG_ line of config = [...] gets the profile file, without a line.
    let inline = fragments
        .iter()
        .find(|f| f.name == "profile-inline")
        .unwrap();
    assert_eq!(
        inline.origins["CONFIG_LUNAR_INLINE"],
        "profiles/p-file.toml"
    );
}

#[test]
fn a_profile_defconfig_writes_the_lines_its_config_array_wrote() {
    let root = temp_project("profile-defconfig");
    fs::write(
        root.join("profiles/p-array.toml"),
        "name = \"p-array\"\nsource = \"android16-6.12\"\nconfig = [\n  \"CONFIG_LUNAR_ZETA=y\",\n  \"CONFIG_LUNAR_ALPHA=m\",\n  'CONFIG_LUNAR_TEXT=\"a b\"',\n]\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/p-table.toml"),
        "name = \"p-table\"\nsource = \"android16-6.12\"\n\n[defconfig]\nLUNAR_ZETA = \"y\"\nLUNAR_ALPHA = \"m\"\nLUNAR_TEXT = '\"a b\"'\n\n[cmdline]\nquiet = true\nloglevel = \"4\"\n",
    )
    .unwrap();
    let project = Project::load(&root).unwrap();
    let fragments = |name: &str| {
        lunar_core::build::profile_fragments(&project, &project.profiles[name], &Default::default())
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.text))
            .collect::<Vec<_>>()
    };
    let array = fragments("p-array");
    assert_eq!(array, fragments("p-table"));
    let table = lunar_core::build::profile_fragments(
        &project,
        &project.profiles["p-table"],
        &Default::default(),
    )
    .unwrap();
    assert_eq!(
        table[1].origins["CONFIG_LUNAR_ALPHA"],
        "profiles/p-table.toml:6"
    );
    assert_eq!(
        array[1].1,
        "CONFIG_LUNAR_ZETA=y\nCONFIG_LUNAR_ALPHA=m\nCONFIG_LUNAR_TEXT=\"a b\"\n"
    );
    assert!(project.profiles["p-array"].config.written());
    assert!(!project.profiles["p-table"].config.written());
    let keys: Vec<&String> = project.profiles["p-table"].cmdline.keys().collect();
    assert_eq!(keys, ["loglevel", "quiet"]);

    // Both forms at once, a symbol with CONFIG_ and a bad command line are
    // errors.
    fs::write(
        root.join("profiles/p-both.toml"),
        "name = \"p-both\"\nsource = \"android16-6.12\"\nconfig = []\n\n[defconfig]\nCONFIG_LUNAR_X = \"y\"\nLUNAR_NL = \"y\\nCONFIG_LUNAR_Y=y\"\n\n[cmdline]\n\"bad key\" = 'a\"b'\n",
    )
    .unwrap();
    let error = load_error(&root);
    for expected in [
        "profiles/p-both.toml: config and [defconfig] cannot both be written",
        "profiles/p-both.toml: defconfig: key \"CONFIG_LUNAR_X\" must be an upper-case Kconfig symbol without the CONFIG_ prefix",
        "profiles/p-both.toml: defconfig: value of LUNAR_NL must not contain a line break",
        "profiles/p-both.toml: cmdline: \"bad key\" is not a command line parameter name",
        "profiles/p-both.toml: cmdline.bad key: a command line value cannot contain '\"' or a line break",
    ] {
        assert!(error.contains(expected), "{expected}\n{error}");
    }
    fs::write(
        root.join("profiles/p-both.toml"),
        "name = \"p-both\"\nsource = \"android16-6.12\"\n\n[cmdline]\nquiet = false\n",
    )
    .unwrap();
    assert!(load_error(&root).contains("false is not a command line value"));
}

#[test]
fn check_codes_are_the_first_word_of_a_warning() {
    use lunar_core::build::check_all::warning_code;
    assert_eq!(
        warning_code("config.deprecated: profiles/p.toml: config is deprecated"),
        Some("config.deprecated")
    );
    assert_eq!(
        warning_code("E-BOOT-CMDLINE warning x: y"),
        Some("E-BOOT-CMDLINE")
    );
    assert_eq!(warning_code("N-UNCHECKED note x: y"), Some("N-UNCHECKED"));
    assert_eq!(
        warning_code("profiles/p.toml: feature name a is an alias"),
        None
    );
    assert_eq!(warning_code("E-x lower"), None);
}

const FIXTURE: &str = "fixture-aurora-android14-6.1";

#[test]
fn vendor_refs_are_validated_after_expanding_the_source_kmi_branch() {
    let root = temp_project("bad-expanded-vendor-ref");
    edit(
        &root.join("sources/android14-6.1.toml"),
        "[kmi]\nbranch = \"android14-6.1\"",
        "[kmi]\nbranch = \"android14-6..1\"",
    );
    let err = load_error(&root);
    assert!(
        err.contains("ref expands to \"refs/heads/lunar/android14-6..1\" for android14-6..1, which is not a valid Git branch ref"),
        "{err}"
    );
}

/// Adds a profile of aurora on android14-6.1, which no profile of the
/// repository is: the only one whose device layer selects the WLAN group.
fn add_fixture_profile(root: &Path) {
    fs::write(
        root.join(format!("profiles/{FIXTURE}.toml")),
        format!(
            "name = \"{FIXTURE}\"\ndevice = \"aurora\"\nstock = \"OS3.0.305.0.WNACNXM\"\nsource = \"android14-6.1\"\n"
        ),
    )
    .unwrap();
}

/// The effective profile and the planned module groups of every profile.
fn plans(project: &Project) -> Vec<(String, String, Vec<String>)> {
    project
        .profiles
        .keys()
        .map(|name| {
            let (profile, device) = project.effective_profile(name, &names_as_written).unwrap();
            let groups = lunar_core::build::device_group_dirs(device.as_ref());
            (name.clone(), format!("{:?}", profile.features), groups)
        })
        .collect()
}

#[test]
fn an_aurora_android14_6_1_profile_plans_the_wlan_group() {
    let root = temp_project("aurora-wlan");
    add_fixture_profile(&root);
    let project = Project::load(&root).unwrap();
    let (_, device) = project
        .effective_profile(FIXTURE, &names_as_written)
        .unwrap();
    let device = device.unwrap();
    assert_eq!(device.module_groups, ["groups/demo/wifi"]);
    assert_eq!(
        lunar_core::build::device_group_dirs(Some(&device)),
        ["groups/demo/wifi"]
    );
    // No profile of the repository plans a module group.
    for (name, _, groups) in plans(&project) {
        if name != FIXTURE {
            assert!(groups.is_empty(), "{name}: {groups:?}");
        }
    }
}

/// A group row of `groups/acme/chip-beta` for android14-6.1 and the oplus
/// vendor row it needs, as `lunar vendor lock` writes them.
const SOC_TEST_ROWS: &str = "  },\n\n  {\n    branch = \"android14-6.1\",\n    commit = \"1111111111111111111111111111111111111111\",\n    from = \"project\",\n    id = \"oplus\",\n    ref = \"refs/heads/lunar/android14-6.1\",\n    url = \"https://git.example.com/src-oplus\",\n  },\n]\n\ngroup = [\n  {\n    branch = \"android14-6.1\",\n    builder = \"scripts\",\n    commit = \"1111111111111111111111111111111111111111\",\n    from = \"vendor:oplus\",\n    id = \"groups/acme/chip-beta\",\n    path = \"chip-beta\",\n  },\n\n";

#[test]
fn a_group_of_a_source_repository_vendor_is_located_by_the_lock_and_not_built_by_lunar() {
    let root = temp_project("vendor-group");
    add_fixture_profile(&root);
    let before = plans(&Project::load(&root).unwrap());
    // Selected by the device layer but not in the lock: the project loads,
    // and merging the device names the missing group.
    edit(
        &root.join("boards/device/aurora/device.toml"),
        "\"groups/demo/wifi\" = {},",
        "\"groups/demo/wifi\" = {},\n    \"groups/acme/chip-beta\" = { config = { CONFIG_X = \"m\" } },",
    );
    let project = Project::load(&root).unwrap();
    let err = project
        .effective_profile(FIXTURE, &names_as_written)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "no vendor locked for android14-6.1 has module group groups/acme/chip-beta; run `lunar vendor lock`"
        ),
        "{err:#}"
    );
    // Locked: listed with its location, never planned.
    edit(
        &root.join("lunar.lock"),
        "  },\n]\n\ngroup = [\n",
        SOC_TEST_ROWS,
    );
    let project = Project::load(&root).unwrap();
    assert_eq!(plans(&project), before);
    let (_, device) = project
        .effective_profile(FIXTURE, &names_as_written)
        .unwrap();
    let device = device.unwrap();
    assert_eq!(
        device.module_groups,
        ["groups/acme/chip-beta", "groups/demo/wifi"]
    );
    let soc = &device.module_group_configs[0];
    assert_eq!(
        serde_json::to_value(&soc.location).unwrap(),
        serde_json::json!({
            "vendor": "oplus",
            "branch": "android14-6.1",
            "path": "chip-beta",
            "commit": "1111111111111111111111111111111111111111",
        })
    );
    assert_eq!(
        serde_json::to_value(soc.built_by).unwrap(),
        serde_json::json!("scripts")
    );
    // Without a lock the project still loads; the merge says why the group
    // is not known.
    fs::remove_file(root.join("lunar.lock")).unwrap();
    let project = Project::load(&root).unwrap();
    let err = project
        .effective_profile(FIXTURE, &names_as_written)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "module group groups/acme/chip-beta is not known because lunar.lock does not exist"
        ),
        "{err:#}"
    );
    // Nor with a lock that does not load.
    fs::write(root.join("lunar.lock"), "version = 9\n").unwrap();
    let project = Project::load(&root).unwrap();
    let err = project
        .effective_profile(FIXTURE, &names_as_written)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "module group groups/acme/chip-beta is not known because lunar.lock did not load: "
        ),
        "{err:#}"
    );
}

#[test]
fn resolving_a_branch_group_rejects_a_stale_vendor_url_or_ref() {
    use lunar_core::config::lock::Lock;

    let root = temp_project("module-group-vendor-mismatch");
    add_fixture_profile(&root);
    let lock = Lock::load(&root).unwrap();
    let original = lock.vendor_at("qcom", "android14-6.1").unwrap();
    for field in ["url", "ref"] {
        let mut edited = lock.clone();
        let mut vendor = original.clone();
        match field {
            "url" => vendor.url = "https://example.com/elsewhere".to_string(),
            _ => vendor.reference = Some("refs/heads/updated/android14-6.1".to_string()),
        }
        edited.set_vendor(vendor);
        fs::write(Lock::path(&root), edited.to_toml().unwrap()).unwrap();
        let project = Project::load(&root).unwrap();
        let err = project
            .effective_profile(FIXTURE, &names_as_written)
            .unwrap_err();
        assert_eq!(err.details.code, Some("vendor.lock_mismatch"), "{err}");
        assert!(err.to_string().contains("lunar vendor lock"), "{err}");
    }
}

#[test]
fn an_external_names_no_module_group() {
    let root = temp_project("external-group-gone");
    edit(
        &root.join("lunar.toml"),
        "external = [\n",
        "external = [\n  {\n    group = \"groups/oplus/x\",\n    id = \"src-x\",\n    ref = \"refs/heads/x\",\n    url = \"https://example.com/x.git\",\n  },\n\n",
    );
    let error = load_error(&root);
    assert!(error.contains("unknown field `group`"), "{error}");
}

#[test]
fn index_entries_are_validated() {
    let root = temp_project("index-ok");
    let lunar_toml = root.join("lunar.toml");
    let text = fs::read_to_string(&lunar_toml).unwrap();
    let with = |entries: &str| format!("index = [{entries}]\n{text}");
    fs::write(
        &lunar_toml,
        with("{ name = \"acme\", url = \"https://github.com/acme/lunar-index\" }, { name = \"more-2\", url = \"https://example.com/more.git\" }"),
    )
    .unwrap();
    let project = Project::load(&root).unwrap();
    let names: Vec<&str> = project
        .config
        .indexes
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(names, ["acme", "more-2"]);
    assert!(
        Project::load(&temp_project("index-none"))
            .unwrap()
            .config
            .indexes
            .is_empty()
    );
    for (name, entries, expected) in [
        (
            "index-name",
            "{ name = \"Acme\", url = \"https://github.com/acme/lunar-index\" }",
            "index \"Acme\": name must be lower-case letters",
        ),
        (
            "index-official-name",
            "{ name = \"lunar\", url = \"https://github.com/acme/lunar-index\" }",
            "index lunar: the name is the official index's",
        ),
        (
            "index-official-url",
            "{ name = \"official\", url = \"https://github.com/lunation-studio/lunarkernel_index_oss.git\" }",
            "index official: url is the official index",
        ),
        (
            "index-ssh",
            "{ name = \"acme\", url = \"git@github.com:acme/lunar-index\" }",
            "index acme: url \"git@github.com:acme/lunar-index\" must be an https URL",
        ),
        (
            "index-twice",
            "{ name = \"acme\", url = \"https://github.com/acme/a\" }, { name = \"acme\", url = \"https://github.com/acme/b\" }",
            "index acme is listed more than once",
        ),
        (
            "index-same-url",
            "{ name = \"a\", url = \"https://github.com/acme/a\" }, { name = \"b\", url = \"https://github.com/ACME/a/\" }",
            "index b: url https://github.com/ACME/a/ is listed by another index entry",
        ),
        (
            "index-unknown",
            "{ name = \"acme\", url = \"https://github.com/acme/a\", ref = \"main\" }",
            "unknown field `ref`",
        ),
    ] {
        let root = temp_project(name);
        fs::write(root.join("lunar.toml"), with(entries)).unwrap();
        let error = load_error(&root);
        assert!(error.contains(expected), "{name}: {error}");
    }
}

#[test]
fn device_data_entries_are_validated() {
    let root = temp_project("devices-ok");
    let lunar_toml = root.join("lunar.toml");
    let text = fs::read_to_string(&lunar_toml).unwrap();
    let with = |entries: &str| format!("devices = [{entries}]\n{text}");
    fs::write(
        &lunar_toml,
        with("{ url = \"git@github.com:Org/Data.git\", ref = \"main\" }"),
    )
    .unwrap();
    let project = Project::load(&root).unwrap();
    assert_eq!(project.config.device_data.len(), 1);
    assert_eq!(project.config.device_data[0].reference, "main");
    // Absent: no device data.
    assert!(
        Project::load(&temp_project("devices-none"))
            .unwrap()
            .config
            .device_data
            .is_empty()
    );
    for (name, entries, expected) in [
        (
            "devices-file",
            "{ url = \"file:///srv/data\", ref = \"main\" }",
            "devices: url \"file:///srv/data\"",
        ),
        (
            "devices-path",
            "{ url = \"../data\", ref = \"main\" }",
            "devices: url \"../data\"",
        ),
        (
            "devices-twice",
            "{ url = \"https://github.com/Org/Data\", ref = \"main\" }, { url = \"git@github.com:Org/Data.git\", ref = \"dev\" }",
            "devices: github.com/Org/Data is listed more than once",
        ),
        (
            "devices-ref",
            "{ url = \"https://github.com/Org/Data\", ref = \" \" }",
            "must be a branch, tag or commit name",
        ),
        (
            "devices-no-ref",
            "{ url = \"https://github.com/Org/Data\" }",
            "missing field `ref`",
        ),
        (
            "devices-unknown",
            "{ url = \"https://github.com/Org/Data\", ref = \"main\", path = \"x\" }",
            "unknown field `path`",
        ),
    ] {
        let root = temp_project(name);
        fs::write(root.join("lunar.toml"), with(entries)).unwrap();
        let error = load_error(&root);
        assert!(error.contains(expected), "{name}: {error}");
    }
}
