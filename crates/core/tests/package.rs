// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use lunar_core::config::Project;
use lunar_core::config::lock::LockedAk3;
use lunar_core::infra::error::ConfigError;
use lunar_core::infra::home::{self, Home};
use lunar_core::package::ak3::Installed;
use lunar_core::package::{self, BuildInfo, PackageSpec};
use lunar_core::source::content::sha256_file;

const AK3_COMMIT: &str = "020dfeccf9d7e962a48400fc94d3e451df92eead";
const EPOCH: i64 = 1_749_717_677;

fn fixture_project() -> PathBuf {
    workspace().join("tests/fixtures/project")
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn put(root: &Path, relative: &str, data: &str, mode: u32) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

/// The content key of a working tree's plugin directory.
const KEY: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

struct Case {
    project: Project,
    home: Home,
    ak3: Installed,
    dist: PathBuf,
}

fn build_json(profile: &str, unsafe_options: &[&str], image_sha: &str) -> String {
    let unsafe_keys: Vec<serde_json::Value> = unsafe_options
        .iter()
        .map(|key| {
            serde_json::json!({
                "key": key,
                "suffix": "forceload",
                "effects": ["module_versions_ignored", "module_signatures_invalid"],
                "banner": ["Modversions and vermagic checks are disabled."],
                "selects": [format!("core/{key}")],
                "plugin": "force-module-load",
                "from": "vendor:lunar",
                "commit": null,
                "doc": "plugins/force-module-load/README.md",
            })
        })
        .collect();
    serde_json::json!({
        "build_id": "b1",
        "kind": "profile",
        "profile": profile,
        "version": "2026.10.1",
        "source": "android14-6.1",
        "tag": "android14-6.1-2025-06_r17",
        "commit": "b736d0489dcde491f3fb9e8a1ab814845924f1f7",
        "kernel_release": "6.1.138-android14-11-lunar-2026.10.1",
        "image_sha256": image_sha,
        "source_date_epoch": EPOCH,
        "features": [{"name": "lunar_hooks", "mode": "builtin", "summary": "x"}],
        "unsafe": unsafe_options,
        "unsafe_effects": if unsafe_options.is_empty() {
            serde_json::json!([])
        } else {
            serde_json::json!(["module_versions_ignored", "module_signatures_invalid"])
        },
        "unsafe_keys": unsafe_keys,
        "toolchains": [{"component": "clang", "version": "r487747c"}],
        "vendors": [
            {"id": "lunar", "repo": "r", "commit": null, "dirty": true, "path": "/v", "head": "1ae8401"},
        ],
        "capabilities": {"rust_runtime": {"provider": "lunar_hooks"}},
        "plugins": {"lunar-rust": {"scan": {
            "schema_version": 1,
            "runtime": "lunar_hooks",
            "from": "vendor:lunar",
            "origin": "working-tree",
            "revision": KEY,
            "gates": ["unsafe"],
            "units": ["lunar_hooks"],
            "outside": [],
            "covered": 1,
            "inputs": "0".repeat(64),
            "findings": {"E-RUST": 0},
        }, "inspect": {
            "schema_version": 1,
            "origin": "working-tree",
            "revision": KEY,
            "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
            "units": ["image", "lunar_hooks"],
            "counts": {
                "image": {"probes": 0, "signature_objects": 0, "slots": 0, "legacy_entries": 0},
                "lunar_hooks": {"probes": 1, "signature_objects": 1, "slots": 0, "legacy_entries": 0},
            },
            "pass": 1,
        }}},
        "repo_sha": "a7bb384c",
        "repo_dirty": false,
        "zeta": 1,
        "alpha": 2,
    })
    .to_string()
}

fn case(name: &str, profile: &str, unsafe_options: &[&str]) -> Case {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("package-tests")
        .join(name);
    if base.exists() {
        home::remove_tree(&base).unwrap();
    }
    let ak3_dir = base.join("ak3");
    put(&ak3_dir, "anykernel.sh", "# upstream\n", 0o755);
    put(&ak3_dir, "LICENSE", "license\n", 0o644);
    put(&ak3_dir, "README.md", "readme\n", 0o644);
    put(&ak3_dir, ".github/FUNDING.yml", "x\n", 0o644);
    put(&ak3_dir, "ramdisk/placeholder", "", 0o644);
    put(&ak3_dir, "tools/ak3-core.sh", "core\n", 0o755);
    put(
        &ak3_dir,
        "META-INF/com/google/android/update-binary",
        "#!/bin/sh\n",
        0o755,
    );
    let home = Home::new(base.join("home"));
    home.ensure().unwrap();
    let dist = home.join("dist/b1").unwrap();
    fs::create_dir_all(&dist).unwrap();
    fs::write(dist.join("Image"), vec![3u8; 50_000]).unwrap();
    let image_sha = sha256_file(&dist.join("Image")).unwrap();
    fs::write(
        dist.join("build.json"),
        build_json(profile, unsafe_options, &image_sha),
    )
    .unwrap();
    Case {
        project: Project::load(&fixture_project()).unwrap(),
        home,
        ak3: Installed {
            dir: ak3_dir,
            locked: LockedAk3 {
                repo: "https://github.com/osm0sis/AnyKernel3".to_string(),
                reference: "master".to_string(),
                commit: AK3_COMMIT.to_string(),
                content_sha256: "0".repeat(64),
            },
        },
        dist,
    }
}

fn zip_names(path: &Path) -> Vec<String> {
    let output = std::process::Command::new("unzip")
        .arg("-Z1")
        .arg(path)
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn spec_is_derived_from_build_json_and_the_project() {
    let case = case(
        "spec",
        "gki-android14-6.1-forceload",
        &["force_module_load"],
    );
    let info = BuildInfo::read(&case.dist).unwrap();
    let (spec, image) = PackageSpec::from_info(&case.project, &info, AK3_COMMIT).unwrap();
    assert_eq!(image, lunar_core::config::Ak3Image::Image);
    assert_eq!(spec.prefix, "LunarKernel-GKI");
    assert_eq!(spec.kernel_string, "LunarKernel");
    assert_eq!(spec.vendor, "dirty (working tree on 1ae8401)");
    assert_eq!(spec.lunar_commit, "a7bb384c");
    // Another repository from a working tree makes the vendor dirty too,
    // whatever lunar's commit; with every repository locked it is lunar's
    // commit.
    let mut mixed = info.clone();
    mixed.vendors.insert(
        0,
        lunar_core::package::InfoVendor {
            id: "acme".to_string(),
            commit: Some("c9".to_string()),
            dirty: false,
            head: None,
        },
    );
    mixed.vendors[1].commit = Some("c1".to_string());
    mixed.vendors[1].dirty = false;
    mixed.vendors[0].commit = None;
    mixed.vendors[0].dirty = true;
    mixed.vendors[0].head = Some("2bf9512".to_string());
    let (spec, _) = PackageSpec::from_info(&case.project, &mixed, AK3_COMMIT).unwrap();
    assert_eq!(spec.vendor, "dirty (working tree of acme on 2bf9512)");
    mixed.vendors[0].head = None;
    assert_eq!(mixed.vendor_line(), "dirty (working tree of acme)");
    mixed.vendors[0].commit = Some("c9".to_string());
    mixed.vendors[0].dirty = false;
    assert_eq!(mixed.vendor_line(), "c1");
    assert_eq!(spec.clang, "r487747c");
    assert!(spec.install_warning.is_none());
    assert_eq!(
        package::package_name(&spec).unwrap(),
        "LunarKernel-GKI-2026.10.1-android14-6.1-forceload.zip"
    );

    let script = package::render_script(&spec).unwrap();
    assert!(script.contains("ui_print 'WARNING: unsafe option force_module_load is enabled.';\n"));
    assert!(script.contains("ui_print 'Modversions and vermagic checks are disabled.';\n"));

    let mut baseline = info.clone();
    baseline.kind = "baseline".to_string();
    assert!(PackageSpec::from_info(&case.project, &baseline, AK3_COMMIT).is_err());

    // A record that names an unsafe key without its suffix (an older lunar
    // wrote it) is refused, not packaged without the suffix.
    let mut old = info.clone();
    old.unsafe_keys.clear();
    let err = PackageSpec::from_info(&case.project, &old, AK3_COMMIT).unwrap_err();
    assert!(format!("{err:#}").contains("older lunar"), "{err:#}");
    let mut bad = info.clone();
    bad.unsafe_keys[0].suffix = "x/../y".to_string();
    assert!(PackageSpec::from_info(&case.project, &bad, AK3_COMMIT).is_err());
}

#[test]
fn package_writes_a_reproducible_zip_and_records_it() {
    let case = case("zip", "gki-android14-6.1", &[]);
    let first = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap();
    assert_eq!(first.name, "LunarKernel-GKI-2026.10.1-android14-6.1.zip");
    assert!(!first.unchanged);
    let zip = case.dist.join(&first.name);
    assert_eq!(first.path, zip.display().to_string());
    assert_eq!(first.sha256, sha256_file(&zip).unwrap());
    assert_eq!(first.size, fs::metadata(&zip).unwrap().len());
    assert_eq!(first.ak3_commit, AK3_COMMIT);
    assert!(!case.dist.join(format!(".{}.tmp", first.name)).exists());

    let names = zip_names(&zip);
    if !names.is_empty() {
        assert_eq!(
            names,
            [
                "Image",
                "LICENSE",
                "META-INF/com/google/android/update-binary",
                "anykernel.sh",
                "tools/ak3-core.sh",
            ]
        );
    }

    let json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(case.dist.join("build.json")).unwrap()).unwrap();
    assert_eq!(json["package"]["sha256"], first.sha256.as_str());
    assert_eq!(json["package"]["name"], first.name.as_str());
    assert!(json["package"].get("unchanged").is_none());
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(keys[keys.len() - 3..], ["zeta", "alpha", "package"]);

    let again = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap();
    assert!(again.unchanged);
    assert_eq!(again.sha256, first.sha256);
    assert_eq!(sha256_file(&zip).unwrap(), first.sha256);
}

#[test]
fn package_refuses_to_replace_different_content_without_force() {
    let case = case("replace", "gki-android14-6.1", &[]);
    let first = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap();
    put(&case.ak3.dir, "tools/extra.sh", "x\n", 0o755);
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("already exists with different content"),
        "{err}"
    );
    assert_eq!(sha256_file(Path::new(&first.path)).unwrap(), first.sha256);
    let forced = package::package(&case.project, &case.home, "b1", &case.ak3, true).unwrap();
    assert_ne!(forced.sha256, first.sha256);
    assert!(!forced.unchanged);
}

#[test]
fn package_refuses_a_scan_record_that_disagrees_with_the_vendor_record() {
    let case = case("scan-record", "gki-android14-6.1", &[]);
    let file = case.dist.join("build.json");
    let mut record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    // A working tree's revision that is not a content key.
    for revision in ["", "key"] {
        let mut odd = record.clone();
        odd["plugins"]["lunar-rust"]["scan"]["revision"] = serde_json::json!(revision);
        fs::write(&file, odd.to_string()).unwrap();
        let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!(
                "has revision {revision}, which is not the content key (a sha256) of the working tree's plugin directory"
            )),
            "{err:#}"
        );
    }
    // The planned provider that the record names, left out of the
    // capabilities.
    let mut unselected = record.clone();
    unselected.as_object_mut().unwrap().remove("capabilities");
    fs::write(&file, unselected.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "build.json plans the runtime provider lunar_hooks that plugins.lunar-rust.scan of build.json records, but does not record it as the rust_runtime provider"
        ),
        "{err:#}"
    );
    // A locked vendor with the block of a working tree.
    record["vendors"] =
        serde_json::json!([{"id": "lunar", "repo": "r", "commit": "c1", "dirty": false}]);
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            &format!("build.json records the locked vendor commit c1, but plugins.lunar-rust.scan of build.json records the plugin as working-tree {KEY}")
        ),
        "{err:#}"
    );
    // A working tree's record relabelled as locked, with the block made
    // to match: it is still dirty and has its path.
    let relabelled = serde_json::json!([{"id": "lunar", "repo": "r", "commit": "c1", "dirty": true, "path": "/v", "head": "1ae8401"}]);
    record["vendors"] = relabelled;
    record["plugins"]["lunar-rust"]["scan"]["origin"] = serde_json::json!("locked");
    record["plugins"]["lunar-rust"]["scan"]["revision"] = serde_json::json!("c1");
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains(
            "build.json records the locked vendor commit c1, but its vendor record also sets dirty"
        ),
        "{err:#}"
    );
    // A build that selected the runtime provider, without the block, with
    // or without a vendor.
    record["vendors"] = serde_json::json!([{"id": "lunar", "repo": "r", "commit": null, "dirty": true, "path": "/v"}]);
    record["capabilities"] = serde_json::json!({"rust_runtime": {"provider": "lunar_hooks"}});
    record.as_object_mut().unwrap().remove("plugins");
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // Without the provider too.
    record.as_object_mut().unwrap().remove("capabilities");
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("build.json records a vendor but no scan record"),
        "{err:#}"
    );
    // A record that leaves the selected provider outside.
    record["capabilities"] = serde_json::json!({"rust_runtime": {"provider": "lunar_hooks"}});
    record["plugins"] = serde_json::json!({"lunar-rust": {"scan": {
        "schema_version": 1,
        "runtime": "lunar_hooks",
        "gates": [],
        "units": [],
        "outside": ["lunar_hooks"],
        "covered": 0,
        "findings": {},
    }}});
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("does not list the runtime provider lunar_hooks in units"),
        "{err:#}"
    );
    record.as_object_mut().unwrap().remove("plugins");
    record["vendors"] = serde_json::json!([]);
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("build.json records lunar_hooks as the rust_runtime provider but no vendor"),
        "{err:#}"
    );
    // Planned features without a vendor, without the provider too.
    record.as_object_mut().unwrap().remove("capabilities");
    fs::write(&file, record.to_string()).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(
        format!("{err:#}")
            .contains("build.json plans the features lunar_hooks but records no vendor"),
        "{err:#}"
    );
    assert!(
        !case
            .dist
            .read_dir()
            .unwrap()
            .any(|e| { e.unwrap().file_name().to_string_lossy().ends_with(".zip") })
    );
}

#[test]
fn package_rejects_a_modified_image_and_missing_ak3_files() {
    let case = case("integrity", "gki-android14-6.1", &[]);
    fs::write(case.dist.join("Image"), "tampered").unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("build.json recorded"), "{err}");

    let case = self::case("missing", "gki-android14-6.1", &[]);
    fs::remove_file(case.ak3.dir.join("LICENSE")).unwrap();
    let err = package::package(&case.project, &case.home, "b1", &case.ak3, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("LICENSE"), "{err}");

    let err = package::package(&case.project, &case.home, "nope", &case.ak3, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("build.json"), "{err}");
}

#[test]
fn unsupported_image_formats_and_missing_sections_are_config_errors() {
    let case = case("config", "gki-android14-6.1", &[]);
    let mut project = case.project.clone();
    {
        let profile = project.profiles.get_mut("gki-android14-6.1").unwrap();
        profile.package.ak3.as_mut().unwrap().image = lunar_core::config::Ak3Image::ImageLz4;
    }
    let err = package::package(&project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(err.is::<ConfigError>(), "{err}");
    assert!(err.to_string().contains("not supported yet"), "{err}");

    project
        .profiles
        .get_mut("gki-android14-6.1")
        .unwrap()
        .package
        .ak3 = None;
    let err = package::package(&project, &case.home, "b1", &case.ak3, false).unwrap_err();
    assert!(err.is::<ConfigError>(), "{err}");
    assert!(err.to_string().contains("[package.ak3]"), "{err}");
}

#[test]
fn a_build_json_from_before_features_named_their_plugin_verifies_and_packages_the_same() {
    // The record of a build made before features named their plugin: the
    // blocklist feature among the features, and the module-blocklist
    // plugin as the source of the modules it expects not to load.
    let case = case("pre-binding", "gki-android14-6.1", &[]);
    let file = case.dist.join("build.json");
    let mut record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    record["features"] = serde_json::json!([
        {"name": "core/blocklist", "mode": "builtin", "summary": "Kernel-side module blocklist"},
        {"name": "lunar_hooks", "mode": "builtin", "summary": "x"},
        {"name": "lunar_info", "mode": "module", "summary": "y"},
    ]);
    // The scan record accounts for every planned feature.
    record["plugins"]["lunar-rust"]["scan"]["outside"] =
        serde_json::json!(["core/blocklist", "lunar_info"]);
    record["expect"] = serde_json::json!({
        "modules_not_loaded": {
            "names": ["qcom_cpufreq_hw", "rdbg"],
            "sources": {
                "qcom_cpufreq_hw": ["list:qcom-debug (plugin module-blocklist)"],
                "rdbg": [
                    "list:qcom-debug (plugin module-blocklist)",
                    "profile (plugin module-blocklist)",
                ],
            },
            "logs": {
                "qcom_cpufreq_hw": ["lunar: module {name} is blocked by the kernel blocklist"],
                "rdbg": ["lunar: module {name} is blocked by the kernel blocklist"],
            },
        },
    });
    fs::write(&file, record.to_string()).unwrap();
    fs::write(
        case.dist.join("vmlinux.symvers"),
        "0x00000001\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n",
    )
    .unwrap();

    // verify expects the same modules not to load, from the same sources.
    let reference =
        lunar_core::device::verify::load_build(&case.project, &case.home, "b1").unwrap();
    assert_eq!(
        reference.kernel_blocklist.iter().collect::<Vec<_>>(),
        ["qcom_cpufreq_hw", "rdbg"]
    );
    assert_eq!(
        reference.kernel_blocklist_sources["qcom_cpufreq_hw"],
        ["list:qcom-debug (plugin module-blocklist)"]
    );
    assert_eq!(
        reference.kernel_blocklist_sources["rdbg"],
        [
            "list:qcom-debug (plugin module-blocklist)",
            "profile (plugin module-blocklist)"
        ]
    );

    // package packages the same features.
    let info = BuildInfo::read(&case.dist).unwrap();
    let (spec, _) = PackageSpec::from_info(&case.project, &info, AK3_COMMIT).unwrap();
    let pair = |name: &str, mode: &str| (name.to_string(), mode.to_string());
    assert_eq!(
        spec.features,
        [
            pair("core/blocklist", "builtin"),
            pair("lunar_hooks", "builtin"),
            pair("lunar_info", "module"),
        ]
    );
    assert!(
        package::render_comment(&spec).contains(
            "\nfeatures: core/blocklist (builtin), lunar_hooks (builtin), lunar_info (module)\n"
        ),
        "{}",
        package::render_comment(&spec)
    );
    let packaged = package::package(&case.project, &case.home, "b1", &case.ak3, false).unwrap();
    assert_eq!(packaged.name, "LunarKernel-GKI-2026.10.1-android14-6.1.zip");
}
