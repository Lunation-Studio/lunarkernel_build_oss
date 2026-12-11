// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "../../core/tests/support/mod.rs"]
mod support;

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
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("cli-tests")
        .join(name)
}

fn lunar_in(project: &Path, args: &[&str]) -> Output {
    lunar_with_home(project, &tmp("home"), args)
}

fn lunar_command(project: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lunar"));
    command
        .args(args)
        .arg("--project")
        .arg(project)
        .arg("--home")
        .arg(home)
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .env_remove("LUNAR_DELEGATED")
        // No lunar installed for lunar's user hands a command over.
        .env("XDG_DATA_HOME", tmp("no-installed-lunars"));
    command
}

fn lunar_with_home(project: &Path, home: &Path, args: &[&str]) -> Output {
    lunar_command(project, home, args).output().unwrap()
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

fn lunar(args: &[&str]) -> Output {
    lunar_in(&fixture_project(), args)
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).expect("stdout is one JSON document")
}

fn error_document(output: &Output, code: &str, exit_code: i32) -> serde_json::Value {
    assert_eq!(output.status.code(), Some(exit_code), "{output:?}");
    let value = json(output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value.as_object().unwrap().len(), 2);
    let error = value["error"].as_object().unwrap();
    assert_eq!(error.len(), 7);
    assert_eq!(error["code"], code);
    assert_eq!(error["exit_code"], exit_code);
    assert!(!error["message"].as_str().unwrap().is_empty());
    for key in ["at", "why", "hint"] {
        assert!(error[key].is_null() || error[key].is_string(), "{key}");
    }
    assert!(
        error["next"]
            .as_array()
            .unwrap()
            .iter()
            .all(|cmd| cmd.is_string())
    );
    value
}

#[test]
fn profile_stock_stand_in_is_printed_as_a_note() {
    let root = copied_project("stock-note-project");
    let vendor = tmp("stock-note-vendor");
    let home = tmp("stock-note-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    for (id, sections) in [
        ("a", "[relations]\nrequires = [\"b\"]"),
        ("b", "[stock]\nreplaces = [\"stock_b\"]"),
    ] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n{sections}\n[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    fs::write(root.join("profiles/stock-note.toml"),
        "name = \"stock-note\"\nsource = \"android16-6.12\"\nfeatures = [{ name = \"a\", mode = \"module\" }]\n"
    ).unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "profile",
            "show",
            "stock-note",
            "--resolved",
            "--json",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let note = "N-STOCK note a/manifest.toml a requires b: satisfied by stock module(s) stock_b";
    assert_eq!(String::from_utf8_lossy(&output.stderr), format!("{note}\n"));
    // --quiet keeps the result and drops the note.
    let quiet = lunar_with_home(
        &root,
        &home,
        &[
            "-q",
            "profile",
            "show",
            "stock-note",
            "--resolved",
            "--json",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ],
    );
    assert_eq!(quiet.status.code(), Some(0), "{quiet:?}");
    assert!(quiet.stderr.is_empty(), "{quiet:?}");
    assert_eq!(json(&quiet), json(&output));
    let value = json(&output);
    assert_eq!(value["warnings"], serde_json::json!([note]));
    assert_eq!(value["features"].as_array().unwrap().len(), 1);
    assert_eq!(value["features"][0]["id"], "a");
}

#[test]
fn build_plan_reports_a_written_value_that_equals_the_derived_one() {
    let root = copied_project("redundant-plan-project");
    let vendor = tmp("redundant-plan-vendor");
    let home = tmp("redundant-plan-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    let dir = vendor.join("a");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.toml"),
        "name = \"a\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
    ).unwrap();
    // Both modes: the enable type is tristate without writing it.
    fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(dir.join("config.toml"), "[enable]\ntype = \"tristate\"\n").unwrap();
    fs::write(dir.join("a.c"), "// SPDX-License-Identifier: GPL-2.0\n").unwrap();
    fs::write(
        root.join("profiles/redundant.toml"),
        "name = \"redundant\"\nsource = \"android16-6.12\"\nfeatures = [\"a\"]\n",
    )
    .unwrap();
    let plan = |extra: &[&str]| {
        let mut args = vec![
            "build",
            "redundant",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        lunar_with_home(&root, &home, &args)
    };
    // W-REDUNDANT is a lint: it stops the plan until it is lowered.
    let output = plan(&[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(value["error"]["code"], "config.invalid", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("W-REDUNDANT error a/config.toml:2"),
        "{value}"
    );
    let output = plan(&["--warn", "W-REDUNDANT"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    let warnings: Vec<&str> = value["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .filter(|w| w.starts_with("W-REDUNDANT"))
        .collect();
    assert_eq!(warnings.len(), 1, "{value}");
    assert!(
        warnings[0].starts_with("W-REDUNDANT warning a/config.toml"),
        "{}",
        warnings[0]
    );
}

#[test]
fn build_takes_one_working_tree_per_repository() {
    let root = copied_project("vendor-dirs-project");
    let vendor = tmp("vendor-dirs-vendor");
    let home = tmp("vendor-dirs-home");
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&vendor).unwrap();
    let dir = vendor.to_str().unwrap();
    let plan = |dirs: &[&str]| {
        let mut args = vec!["--json", "build", "any", "--plan"];
        for dir in dirs {
            args.extend(["--vendor-dir", dir]);
        }
        lunar_with_home(&root, &home, &args)
    };
    // lunar's tree twice, with and without its ID.
    let twice = format!("lunar={dir}");
    let output = plan(&[dir, &twice]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(
        value["error"]["code"], "vendor.directory_invalid",
        "{value}"
    );
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--vendor-dir names vendor lunar twice"),
        "{value}"
    );
    // An ID that lunar.toml does not list.
    let unknown = format!("qcom={dir}");
    let output = plan(&[dir, &unknown]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "vendor.unknown");
}

#[test]
fn resolved_shows_include_layer_relations_and_their_sources() {
    let root = copied_project("layer-relations-project");
    let vendor = tmp("layer-relations-vendor");
    let home = tmp("layer-relations-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    for id in ["a", "b", "c"] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    for dir in [
        "boards/soc/v",
        "boards/oem/fixture/os",
        "boards/device/fixture/stock",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("boards/soc/v/fixture.toml"), "").unwrap();
    fs::write(
        root.join("boards/oem/fixture/oem.toml"),
        "[kernel.\"android16-6.12\".relations.a]\nrequires = [\"b\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("boards/oem/fixture/os/os1.toml"),
        "[kernel.\"android16-6.12\".relations.a]\nconflicts = [\"c\"]\n",
    )
    .unwrap();
    fs::write(root.join("boards/device/fixture/device.toml"), "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\nfeatures = [\"a\", \"b\"]\n").unwrap();
    fs::write(
        root.join("boards/device/fixture/stock/1.0.toml"),
        "os = \"os1\"\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/layer-relations.toml"),
        "name = \"layer-relations\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\n",
    )
    .unwrap();
    for args in [
        vec!["device", "show", "fixture", "android16-6.12", "--resolved"],
        vec![
            "profile",
            "show",
            "layer-relations",
            "--resolved",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ],
    ] {
        let human = lunar_with_home(&root, &home, &args);
        assert_eq!(human.status.code(), Some(0), "{human:?}");
        let paths = [
            (root.as_path(), "<project>"),
            (vendor.as_path(), "<vendor>"),
            (home.as_path(), "<home>"),
        ];
        golden(
            &format!("text/{}-resolved.txt", args[0]),
            &masked(&stdout(&human), &paths),
        );
        for token in [
            "a        requires   b       oem    boards/oem/fixture/oem.toml\n",
            "a        conflicts  c       os     boards/oem/fixture/os/os1.toml\n",
        ] {
            assert!(stdout(&human).contains(token), "{human:?}");
        }
        let mut args = args;
        args.push("--json");
        let output = lunar_with_home(&root, &home, &args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let value = json(&output);
        assert_eq!(
            value["relations"],
            serde_json::json!([
                {"feature": "a", "requires": ["b"], "conflicts": [], "layer": "oem", "file": "boards/oem/fixture/oem.toml"},
                {"feature": "a", "requires": [], "conflicts": ["c"], "layer": "os", "file": "boards/oem/fixture/os/os1.toml"}
            ])
        );
    }
}

#[test]
fn each_stock_file_is_merged_without_a_profile() {
    let root = copied_project("each-stock-project");
    let vendor = tmp("each-stock-vendor");
    let home = tmp("each-stock-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    for id in ["a", "b"] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    let files = [
        ("boards/soc/v/fixture.toml", ""),
        ("boards/oem/fixture/oem.toml", ""),
        ("boards/oem/fixture/os/os1.toml", ""),
        // Only the second stock file's OS version adds a feature and an
        // exclude that matches nothing.
        (
            "boards/oem/fixture/os/os2.toml",
            "[kernel.\"android16-6.12\"]\nfeatures = [\"b\"]\nexclude = [\"no/such\"]\n",
        ),
        (
            "boards/device/fixture/device.toml",
            "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\nfeatures = [\"a\"]\nexclude = [\"no/other\"]\n",
        ),
        ("boards/device/fixture/stock/1.0.toml", "os = \"os1\"\n"),
        ("boards/device/fixture/stock/2.0.toml", "os = \"os2\"\n"),
    ];
    for (file, text) in files {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let dir = vendor.to_str().unwrap();

    // check --all: the warning both merges give is reported once for the
    // device, the one only the second gives for that stock file.
    let output = lunar_with_home(
        &root,
        &home,
        &["--json", "check", "--all", "--only", "devices", "--offline"],
    );
    let value = json(&output);
    let warnings: Vec<(String, bool)> = value["sections"][0]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["code"] == "device.warning")
        .map(|p| {
            (
                p["subject"].as_str().unwrap().to_string(),
                p["message"].as_str().unwrap().contains("no/such"),
            )
        })
        .collect();
    assert_eq!(
        warnings,
        [
            ("fixture/android16-6.12".to_string(), false),
            ("fixture/android16-6.12/2.0".to_string(), true),
        ],
        "{value}"
    );

    // gaps: each module set is checked, shared items appear once, and an
    // item only one stock file gives names it.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "device",
            "gaps",
            "fixture",
            "android16-6.12",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    let items = value["items"].as_array().unwrap();
    let count = |code: &str, subject: &str| {
        items
            .iter()
            .filter(|i| i["code"] == code && i["subject"].as_str().unwrap().contains(subject))
            .count()
    };
    assert_eq!(count("G-PROFILE", "profile"), 1, "{value}");
    assert_eq!(count("G-MODSET", "fixture-1.0"), 1, "{value}");
    assert_eq!(count("G-MODSET", "fixture-2.0"), 1, "{value}");
    let b: Vec<&str> = items
        .iter()
        .filter(|i| i["code"] == "G-FEATURE" && i["subject"] == "b")
        .map(|i| i["reason"].as_str().unwrap())
        .collect();
    assert_eq!(b.len(), 1, "{value}");
    assert!(b[0].ends_with(" (stock 2.0)"), "{value}");

    // show --resolved: the top level keeps every module set, the second
    // merge is in other_stocks, and the shared warning is printed once.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "device",
            "show",
            "fixture",
            "android16-6.12",
            "--resolved",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["stock"], "1.0");
    assert_eq!(
        value["module_sets"],
        serde_json::json!(["fixture-1.0", "fixture-2.0"])
    );
    assert_eq!(value["other_stocks"][0]["stock"], "2.0");
    assert_eq!(
        value["other_stocks"][0]["module_sets"],
        serde_json::json!(["fixture-2.0"])
    );
    let err = String::from_utf8(output.stderr).unwrap();
    assert_eq!(err.matches("no/other").count(), 1, "{err}");
    assert!(
        err.contains("no/such") && err.contains("(stock 2.0)"),
        "{err}"
    );
}

#[test]
fn hw_drivers_are_checked_in_merges_only() {
    let root = copied_project("hw-layer-project");
    let vendor = tmp("hw-layer-vendor");
    let home = tmp("hw-layer-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    // Only the fixture's boards and profiles, so every E-HW-LAYER below
    // comes from them.
    for dir in ["boards", "profiles"] {
        fs::remove_dir_all(root.join(dir)).unwrap();
    }
    for id in [
        "hw/tof",
        "hw/flash",
        "hw/ir",
        "oems/fixture/hw/gpio",
        "oems/fixture/hw/led",
        "kernel/plain",
    ] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        // A driver lists what it probes (E-HW-BINDS).
        let boot = if id == "kernel/plain" {
            ""
        } else {
            "[boot]\nbinds = { none = \"a fixture\" }\n"
        };
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n{boot}[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    // oems/fixture is a member vendor, so its hw/ is a hardware driver
    // directory too.
    let manifest = |id: &str, namespace: &str, extra: &str| {
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
        )
    };
    fs::write(
        vendor.join("vendor.toml"),
        manifest("lunar", "", "members = [\"oems/fixture\"]\n"),
    )
    .unwrap();
    fs::write(
        vendor.join("oems/fixture/vendor.toml"),
        manifest("lunar-fixture", "oems/fixture", "requires = [\"lunar\"]\n"),
    )
    .unwrap();
    // A hw/ driver in the SoC or device layer is where it belongs; the same
    // kind of driver in the OEM, OEM OS version or profile layer is reported.
    let files = [
        (
            "boards/soc/v/fixture.toml",
            "[kernel.\"android16-6.12\"]\nfeatures = [\"hw/tof\"]\n",
        ),
        (
            "boards/oem/fixture/oem.toml",
            "[kernel.\"android16-6.12\"]\nfeatures = [\"oems/fixture/hw/gpio\"]\n",
        ),
        (
            "boards/oem/fixture/os/os1.toml",
            "[kernel.\"android16-6.12\"]\nfeatures = [\"hw/flash\"]\n",
        ),
        (
            "boards/device/fixture/device.toml",
            "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\nfeatures = [\"oems/fixture/hw/led\", \"kernel/plain\"]\n",
        ),
        ("boards/device/fixture/stock/1.0.toml", "os = \"os1\"\n"),
        (
            "profiles/hw-merge.toml",
            "name = \"hw-merge\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\nfeatures = [\"hw/ir\"]\n",
        ),
        // Without a device the profile is the only layer: nothing to report.
        (
            "profiles/hw-alone.toml",
            "name = \"hw-alone\"\nsource = \"android16-6.12\"\nfeatures = [\"hw/ir\", \"oems/fixture/hw/gpio\"]\n",
        ),
    ];
    for (file, text) in files {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let dir = vendor.to_str().unwrap();
    let oem = "E-HW-LAYER error boards/oem/fixture/oem.toml:2 oems/fixture/hw/gpio is a hardware driver under oems/fixture/hw/, enabled by the oem layer; enable it in the device or SoC layer of the hardware it drives";
    let os = "E-HW-LAYER error boards/oem/fixture/os/os1.toml:2 hw/flash is a hardware driver under hw/, enabled by the os layer; enable it in the device or SoC layer of the hardware it drives";
    let profile = "E-HW-LAYER error profiles/hw-merge.toml:5 hw/ir is a hardware driver under hw/, enabled by the profile layer; enable it in the device or SoC layer of the hardware it drives";

    // check --all: the devices section reports the device's merge, the
    // profiles section the profile that names the device and not the one
    // without. It is an error.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--strict",
            "--only",
            "devices",
            "--only",
            "profiles",
            "--offline",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    let mut found: Vec<(String, String, String, String)> = Vec::new();
    for section in value["sections"].as_array().unwrap() {
        assert_eq!(section["status"], "fail", "{value}");
        for p in section["problems"].as_array().unwrap() {
            if p["code"] == "E-HW-LAYER" {
                assert_eq!(p["level"], "error", "{value}");
                found.push((
                    section["name"].as_str().unwrap().to_string(),
                    p["subject"].as_str().unwrap().to_string(),
                    p["file"].as_str().unwrap().to_string(),
                    p["message"].as_str().unwrap().to_string(),
                ));
            }
        }
    }
    found.sort();
    // The line of check --all prints the code and the level itself; the
    // message starts at the file.
    let row = |section: &str, subject: &str, file: &str, message: &str| {
        (
            section.to_string(),
            subject.to_string(),
            file.to_string(),
            message.splitn(3, ' ').nth(2).unwrap().to_string(),
        )
    };
    assert_eq!(
        found,
        [
            row(
                "devices",
                "fixture/android16-6.12",
                "boards/device/fixture/device.toml",
                oem
            ),
            row(
                "devices",
                "fixture/android16-6.12",
                "boards/device/fixture/device.toml",
                os
            ),
            row("profiles", "hw-merge", "profiles/hw-merge.toml", oem),
            row("profiles", "hw-merge", "profiles/hw-merge.toml", os),
            row("profiles", "hw-merge", "profiles/hw-merge.toml", profile),
        ],
        "{value}"
    );
    assert_eq!(value["status"], "fail", "{value}");
    assert_eq!(output.status.code(), Some(4), "{output:?}");

    // profile show --resolved reads the same merge.
    for (name, expected) in [("hw-merge", vec![oem, os, profile]), ("hw-alone", vec![])] {
        let output = lunar_with_home(
            &root,
            &home,
            &[
                "--json",
                "profile",
                "show",
                name,
                "--resolved",
                "--vendor-dir",
                dir,
            ],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let value = json(&output);
        let mut layers: Vec<&str> = value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .filter(|w| w.starts_with("E-HW-LAYER "))
            .collect();
        layers.sort_unstable();
        assert_eq!(layers, expected, "{name}: {value}");
    }
}

#[test]
fn a_profile_without_a_device_provides_the_task_vendor_area() {
    let root = copied_project("task-area-project");
    let vendor = tmp("task-area-vendor");
    let home = tmp("task-area-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    for dir in ["boards", "profiles"] {
        fs::remove_dir_all(root.join(dir)).unwrap();
    }
    for (id, boot) in [
        (
            "sched/walt",
            "[boot]\ncmdline = { android_arch_task_struct_size = { min = 720 } }\n",
        ),
        // The provider is found by its capability, not by its ID.
        ("core/area_keeper", "[provides]\ntask_vendor_area = {}\n"),
        ("kernel/plain", ""),
    ] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        // The provider lists its branches by name, each with its patch.
        let branches = if id == "core/area_keeper" {
            fs::create_dir_all(dir.join("patches/android16-6.12")).unwrap();
            fs::write(dir.join("patches/android16-6.12/0001-reserve.patch"), "").unwrap();
            "android16-6.12"
        } else {
            "*"
        };
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"{branches}\"]\n{boot}[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    let profile = |name: &str, rest: &str| {
        (
            format!("profiles/{name}.toml"),
            format!("name = \"{name}\"\nsource = \"android16-6.12\"\n{rest}"),
        )
    };
    let files = [
        profile(
            "area-missing",
            "features = [\"kernel/plain\", \"sched/walt\"]\n",
        ),
        profile(
            "area-builtin",
            "features = [\"sched/walt\", \"core/area_keeper\"]\n",
        ),
        profile(
            "area-cmdline",
            "features = [\"sched/walt\"]\ncmdline = { android_arch_task_struct_size = \"1024\" }\n",
        ),
        profile(
            "area-small",
            "features = [\"sched/walt\"]\ncmdline = { android_arch_task_struct_size = \"512\" }\n",
        ),
        profile("area-unneeded", "features = [\"kernel/plain\"]\n"),
        // With a device the merged command line is checked against the
        // stock images instead (E-BOOT-CMDLINE), not here.
        profile(
            "area-device",
            "device = \"fixture\"\nstock = \"1.0\"\nfeatures = [\"sched/walt\"]\n",
        ),
        ("boards/soc/v/fixture.toml".to_string(), String::new()),
        ("boards/oem/fixture/oem.toml".to_string(), String::new()),
        ("boards/oem/fixture/os/os1.toml".to_string(), String::new()),
        (
            "boards/device/fixture/device.toml".to_string(),
            "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\n".to_string(),
        ),
        (
            "boards/device/fixture/stock/1.0.toml".to_string(),
            "os = \"os1\"\n".to_string(),
        ),
    ];
    for (file, text) in files {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let dir = vendor.to_str().unwrap();
    let missing = "E-BOOT-TASK-AREA error profiles/area-missing.toml:3 sched/walt needs android_arch_task_struct_size >= 720 for the task vendor area, and a profile without a device has no boot loader command line to give it; select core/area_keeper, which reserves the area without it, or give it in cmdline";
    let small = "E-BOOT-TASK-AREA error profiles/area-small.toml:3 sched/walt needs android_arch_task_struct_size >= 720 for the task vendor area, but profiles/area-small.toml gives android_arch_task_struct_size=512; select core/area_keeper, which reserves the whole area, or raise the value";

    // check --all: an error for each profile that lacks the area.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--strict",
            "--only",
            "profiles",
            "--offline",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    let section = &value["sections"][0];
    assert_eq!(section["name"], "profiles", "{value}");
    assert_eq!(section["status"], "fail", "{value}");
    let mut found: Vec<(&str, &str, &str)> = section["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["code"] == "E-BOOT-TASK-AREA")
        .map(|p| {
            assert_eq!(p["level"], "error", "{value}");
            (
                p["subject"].as_str().unwrap(),
                p["file"].as_str().unwrap(),
                p["message"].as_str().unwrap(),
            )
        })
        .collect();
    found.sort_unstable();
    // The line of check --all prints the code and the level itself.
    let bare = |line: &'static str| line.splitn(3, ' ').nth(2).unwrap();
    assert_eq!(
        found,
        [
            ("area-missing", "profiles/area-missing.toml", bare(missing)),
            ("area-small", "profiles/area-small.toml", bare(small)),
        ],
        "{value}"
    );
    assert_eq!(value["status"], "fail", "{value}");
    assert_eq!(output.status.code(), Some(4), "{output:?}");

    // profile show --resolved lists the same findings and exits 0: it only
    // shows the profile.
    for (name, expected) in [
        ("area-missing", vec![missing]),
        ("area-builtin", vec![]),
        ("area-cmdline", vec![]),
        ("area-small", vec![small]),
        ("area-unneeded", vec![]),
        ("area-device", vec![]),
    ] {
        let output = lunar_with_home(
            &root,
            &home,
            &[
                "--json",
                "profile",
                "show",
                name,
                "--resolved",
                "--vendor-dir",
                dir,
            ],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let value = json(&output);
        let warnings: Vec<&str> = value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .filter(|w| w.starts_with("E-BOOT-TASK-AREA "))
            .collect();
        assert_eq!(warnings, expected, "{name}: {value}");
    }

    // build --plan stops at an error-level finding of the resolution, and
    // plans the profile that reserves the area.
    let plan = |name: &str| {
        lunar_with_home(
            &root,
            &home,
            &["--json", "build", name, "--plan", "--vendor-dir", dir],
        )
    };
    let output = plan("area-missing");
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(value["error"]["code"], "E-BOOT-TASK-AREA", "{value}");
    assert!(
        value.to_string().contains("profiles/area-missing.toml:3"),
        "{value}"
    );
    let output = plan("area-builtin");
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // Without the capability marker the feature reserves nothing as far as
    // lunar knows: selecting it no longer silences the finding.
    let manifest = vendor.join("core/area_keeper/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("[provides]\ntask_vendor_area = {}\n", ""),
    )
    .unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "profile",
            "show",
            "area-builtin",
            "--resolved",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    let warnings: Vec<&str> = value["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .filter(|w| w.starts_with("E-BOOT-TASK-AREA "))
        .collect();
    assert_eq!(
        warnings,
        [
            "E-BOOT-TASK-AREA error profiles/area-builtin.toml:3 sched/walt needs android_arch_task_struct_size >= 720 for the task vendor area, and a profile without a device has no boot loader command line to give it; select a feature that provides task_vendor_area, which reserves the area without it, or give it in cmdline"
        ],
        "{value}"
    );
}

#[test]
fn config_show_resolved_names_the_origin_of_each_value() {
    let output = lunar(&["--runner", "host", "--json", "config", "show", "--resolved"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["schema_version"], 1);
    let value = |key: &str| {
        document["values"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["key"] == key)
            .unwrap_or_else(|| panic!("{key}"))
            .clone()
    };
    assert_eq!(value("general.runner")["value"], "host");
    assert_eq!(value("general.runner")["origin"], "command line");
    assert_eq!(value("general.home")["origin"], "command line");
    assert_eq!(value("ccache.max_size")["origin"], "lunar.toml");
    assert_eq!(value("general.subsystem_menus")["origin"], "default");
    let output = lunar(&["config", "show"]);
    assert!(stdout(&output).contains("[policy]"), "{output:?}");
}

#[test]
fn sources_list() {
    let output = lunar(&["sources", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(text.starts_with("ID "));
    assert!(text.contains("oneplus-sm8650-android14-6.1  ogki    manifest"));

    let output = lunar(&["sources", "list", "--json"]);
    let value = json(&output);
    let sources = value["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 7);
    assert_eq!(sources[0]["id"], "android12-5.10");
    assert_eq!(sources[0]["kmi_generation"], 9);
    for source in sources {
        assert_eq!(
            source["file"],
            format!("sources/{}.toml", source["id"].as_str().unwrap())
        );
    }
    let output = lunar(&["sources", "show", "android16-6.12", "--json"]);
    assert_eq!(json(&output)["file"], "sources/android16-6.12.toml");
}

#[test]
fn version_next() {
    let output = lunar(&["version", "next", "gki", "--date", "2026-10-15"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "2026.10.1\n");

    let output = lunar(&[
        "version",
        "next",
        "ogki",
        "--channel",
        "beta",
        "--date",
        "2026-10-15",
        "--json",
    ]);
    let value = json(&output);
    assert_eq!(value["version"], "2026.10.1-beta.1");
    assert_eq!(value["line"], "ogki");

    let output = lunar(&["version", "next", "gki", "--date", "2026-02-30"]);
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn version_uname() {
    let args = [
        "version",
        "uname",
        "gki-android14-6.1",
        "--version",
        "2026.10.1",
        "--kernel-version",
        "6.1.141",
    ];
    let output = lunar(&args);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(
        text.contains("6.1.141-android14-11-lunar-2026.10.1 (36/64 characters)"),
        "{text}"
    );
    assert!(
        text.contains("CONFIG_LOCALVERSION=\"-android14-11-lunar\""),
        "{text}"
    );
    assert!(text.contains("CONFIG_LOCALVERSION_AUTO=n"));
    assert!(text.contains("LOCALVERSION=-2026.10.1"), "{text}");

    let mut json_args = args.to_vec();
    json_args.push("--json");
    let value = json(&lunar(&json_args));
    assert_eq!(value["release"], "6.1.141-android14-11-lunar-2026.10.1");
    assert_eq!(value["suffix"], "-android14-11-lunar-2026.10.1");
    assert_eq!(value["kernel_version_from"], "flag");
    assert_eq!(value["make_vars"]["LOCALVERSION"], "-2026.10.1");
}

#[test]
fn version_uname_of_a_channel() {
    let (root, vendor, home) = two_vendor_case("uname-channel");
    let dir = vendor.to_str().unwrap();
    let uname = |extra: &[&str]| {
        let mut args = vec!["version", "uname", "two-a", "--json"];
        args.extend_from_slice(extra);
        lunar_command(&root, &home, &args)
            .env("GIT_ALLOW_PROTOCOL", "")
            .output()
            .unwrap()
    };
    // Without --channel or --version: nightly, as `lunar build --plan` has it.
    let output = uname(&[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["channel"]["name"], "nightly");
    let rendered = value["channel"]["uname"].as_str().unwrap();
    assert!(rendered.starts_with("lunar-nightly-"), "{rendered}");
    // The first build of the week: lunar-nightly-<yy>w<ww>a-g<commit>.
    assert!(
        rendered.split('-').nth(2).unwrap().ends_with('a'),
        "{rendered}"
    );
    assert_eq!(value["version"], rendered);
    let plan = lunar_with_home(
        &root,
        &home,
        &["build", "two-a", "--plan", "--json", "--vendor-dir", dir],
    );
    assert_eq!(plan.status.code(), Some(0), "{plan:?}");
    assert_eq!(value["suffix"], json(&plan)["uname_suffix"]);
    // {x} is read, never recorded.
    assert!(!home.join("counters").exists());
    // No release gate: nova is external and the profile's vendor private.
    let output = uname(&[
        "--channel",
        "nova",
        "--day-number",
        "3",
        "--build-sha",
        "0123456789abcdef",
        "--kernel-version",
        "6.12.30",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    let rendered = value["channel"]["uname"].as_str().unwrap();
    assert!(rendered.starts_with("lunar-nova-"), "{rendered}");
    assert!(rendered.ends_with(".3-g01234567"), "{rendered}");
    assert_eq!(value["channel"]["external"], true);
    assert_eq!(value["release"], format!("6.12.30-android16-6-{rendered}"));
    error_document(
        &uname(&["--channel", "nova"]),
        "release.tags_unreachable",
        1,
    );
    for (flag, value, message) in [
        ("--kernel-version", "6.12", "invalid kernel version"),
        ("--build-sha", "0123456", "invalid build sha"),
    ] {
        let error = error_document(
            &uname(&["--channel", "nova", flag, value]),
            "config.invalid",
            4,
        );
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{error}"
        );
    }
    // --version keeps its format and has no channel.
    let output = uname(&["--version", "2026.10.1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value.get("channel"), Some(&serde_json::Value::Null));
    assert_eq!(value["version"], "2026.10.1");
    error_document(
        &uname(&["--channel", "nova", "--day-number", "0"]),
        "cli.usage",
        4,
    );
    error_document(
        &uname(&["--day-number", "2", "--version", "2026.10.1"]),
        "cli.usage",
        4,
    );
    error_document(
        &uname(&["--day-number", "2"]),
        "release.day_number_unused",
        4,
    );
    error_document(
        &uname(&["--channel", "nova", "--version", "2026.10.1"]),
        "cli.usage",
        4,
    );
    error_document(
        &uname(&["--channel", "weekly"]),
        "release.unknown_channel",
        4,
    );
}

#[test]
fn nightly_without_build_sha_is_a_config_error() {
    let output = lunar(&[
        "version",
        "uname",
        "gki-android14-6.1",
        "--version",
        "nightly.20261023",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(4));
    let value = json(&output);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--build-sha")
    );
}

#[test]
fn usage_errors() {
    assert_eq!(
        lunar(&[
            "version",
            "uname",
            "gki-android14-6.1",
            "--version",
            "2026.1.1"
        ])
        .status
        .code(),
        Some(4)
    );
    assert_eq!(
        lunar(&["sources", "check", "--all", "--tag", "x"])
            .status
            .code(),
        Some(4)
    );
    assert_eq!(lunar(&["sources", "check"]).status.code(), Some(4));
}

#[test]
fn unknown_source_json_preserves_the_message_and_adds_guidance() {
    let output = lunar(&["sources", "show", "android99-9.9", "--json"]);
    let value = error_document(&output, "source.unknown", 4);
    assert_eq!(
        value["error"]["message"],
        "unknown source \"android99-9.9\" (known: android12-5.10, android13-5.15, android14-6.1, android15-6.6, android16-6.12, android17-6.18, oneplus-sm8650-android14-6.1)"
    );
    assert_eq!(
        value["error"]["hint"],
        "choose a source id from the configured sources"
    );
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["lunar sources list"])
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn human_errors_include_the_code_hint_and_next_commands() {
    let output = lunar(&["sources", "show", "android99-9.9"]);
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("error[source.unknown]: unknown source \"android99-9.9\""));
    assert!(stderr.ends_with(
        "\nhint: choose a source id from the configured sources\ntry: lunar sources list\n"
    ));
}

#[test]
fn clap_usage_errors_are_json_when_raw_argv_requests_it() {
    let human = lunar(&["sources", "check"]);
    assert_eq!(human.status.code(), Some(4));
    assert!(human.stdout.is_empty());
    let stderr = String::from_utf8(human.stderr).unwrap();
    assert!(stderr.starts_with("error: the following required arguments were not provided:"));
    assert!(stderr.contains("Usage: lunar sources check"));
    assert!(stderr.ends_with("For more information, try '--help'.\n"));
    let output = lunar(&["sources", "check", "--json"]);
    let value = error_document(&output, "cli.usage", 4);
    assert_eq!(
        value["error"]["message"],
        stderr.replacen(
            "Usage: lunar sources check",
            "Usage: lunar sources check --json",
            1
        )
    );
    assert!(output.stderr.is_empty());

    for args in [
        vec!["--json", "soruces"],
        vec!["soruces", "--json"],
        vec!["--json"],
        vec!["verify", "qemu", "b", "--timeout", "soon", "--json"],
    ] {
        let output = lunar(&args);
        error_document(&output, "cli.usage", 4);
        assert!(output.stderr.is_empty());
    }

    // Off a terminal, and with --json, usage errors and help do not depend
    // on COLUMNS.
    let with_columns = |args: &[&str], columns: &str| {
        lunar_command(&fixture_project(), &tmp("home"), args)
            .env("COLUMNS", columns)
            .output()
            .unwrap()
    };
    for args in [&["--json", "vendor"][..], &["vendor"], &["build", "--help"]] {
        let (narrow, wide) = (with_columns(args, "35"), with_columns(args, "200"));
        assert_eq!(narrow.stdout, wide.stdout, "{args:?}");
        assert_eq!(narrow.stderr, wide.stderr, "{args:?}");
    }
}

#[test]
fn help_and_version_keep_their_output_even_with_json() {
    for args in [
        vec!["--help"],
        vec!["--help", "--json"],
        vec!["sources", "--help", "--json"],
        vec!["--version"],
        vec!["--version", "--json"],
    ] {
        let output = lunar(&args);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        assert!(!output.stdout.is_empty());
        assert!(serde_json::from_slice::<serde_json::Value>(&output.stdout).is_err());
    }
}

#[test]
fn common_lookup_errors_keep_their_exit_codes() {
    let root = copied_project("coded-lookups-project");
    let home = tmp("coded-lookups-home");
    let _ = fs::remove_dir_all(&home);
    let cases = [
        (
            vec!["profile", "show", "no-such-profile"],
            "profile.unknown",
            4,
        ),
        (
            vec!["verify", "qemu", "no-such-build"],
            "build.not_found",
            4,
        ),
        (vec!["kmi", "check", "no-such-build"], "build.not_found", 1),
        (vec!["package", "no-such-build"], "build.not_found", 1),
        (
            vec!["modules", "show", "no-such-set"],
            "moduleset.not_found",
            4,
        ),
        (
            vec![
                "fetch",
                "android14-6.1",
                "--tag",
                "android15-6.6-2025-06_r1",
            ],
            "source.tag_invalid",
            4,
        ),
        (
            vec!["verify", "qemu", "b", "--timeout", "0"],
            "cli.argument_invalid",
            4,
        ),
        (vec!["vendor", "list"], "vendor.directory_invalid", 4),
        (
            vec![
                "vendor",
                "list",
                "--vendor-dir",
                "/nonexistent/lunar-vendor",
            ],
            "vendor.directory_invalid",
            1,
        ),
        (
            vec!["profile", "show", "gki-android14-6.1", "--resolved"],
            "vendor.not_locked",
            4,
        ),
    ];
    for (mut args, code, exit_code) in cases {
        args.push("--json");
        let value = error_document(&lunar_with_home(&root, &home, &args), code, exit_code);
        assert!(value["error"]["hint"].is_string());
        assert!(!value["error"]["next"].as_array().unwrap().is_empty());
    }
    // `vendor render` without a named repository reports a tree it cannot
    // read with the plain message it always had; `--vendor` keeps the code.
    let listed = json(&lunar_with_home(
        &root,
        &home,
        &["vendor", "list", "--json"],
    ));
    let rendered = error_document(
        &lunar_with_home(&root, &home, &["vendor", "render", "x", "--json"]),
        "runtime.failed",
        1,
    );
    assert_eq!(rendered["error"]["message"], listed["error"]["message"]);
    error_document(
        &lunar_with_home(
            &root,
            &home,
            &["vendor", "render", "x", "--vendor", "lunar", "--json"],
        ),
        "vendor.directory_invalid",
        4,
    );
    let absent = "/nonexistent/lunar-vendor";
    let render_in = |dir: &str| {
        let args = ["vendor", "render", "x", "--vendor-dir", dir, "--json"];
        lunar_with_home(&root, &home, &args)
    };
    error_document(&render_in(absent), "runtime.failed", 1);
    error_document(
        &render_in(&format!("lunar={absent}")),
        "vendor.directory_invalid",
        1,
    );
    let value = error_document(
        &lunar_with_home(
            &root,
            &home,
            &["verify", "qemu", "b", "--timeout", "0", "--json"],
        ),
        "cli.argument_invalid",
        4,
    );
    assert_eq!(
        value["error"]["message"],
        "--timeout must be at least 1 second"
    );
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["lunar verify qemu b --timeout 120"])
    );
}

#[test]
fn lock_errors_and_missing_baselines_have_specific_guidance() {
    let root = copied_project("coded-lock-project");
    let home = tmp("coded-lock-home");
    let _ = fs::remove_dir_all(&home);
    fs::write(root.join("lunar.lock"), "version = [\n").unwrap();
    let output = lunar_with_home(&root, &home, &["toolchain", "list", "--json"]);
    error_document(&output, "lock.invalid", 4);
    // A lock that does not load stops every project command, so that its
    // sources are not left unchecked.
    let output = lunar_with_home(&root, &home, &["sources", "list", "--json"]);
    error_document(&output, "lock.invalid", 4);
    fs::write(
        root.join("lunar.lock"),
        "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"https://evil.example#@github.com/o/v\"\n",
    )
    .unwrap();
    let output = lunar_with_home(&root, &home, &["sources", "list", "--json"]);
    error_document(&output, "lock.invalid", 4);
    fs::remove_file(root.join("lunar.lock")).unwrap();

    let dist = home.join("dist/b1");
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("build.json"),
        r#"{"source":"android14-6.1","tag":"android14-6.1-2025-06_r17","toolchain_hash":"hash"}"#,
    )
    .unwrap();
    let output = lunar_with_home(&root, &home, &["kmi", "check", "b1", "--json"]);
    let value = error_document(&output, "baseline.not_found", 1);
    assert_eq!(
        value["error"]["next"],
        serde_json::json!([
            command_line(
                &[
                    "baseline",
                    "android14-6.1",
                    "--tag",
                    "android14-6.1-2025-06_r17"
                ],
                &root,
                &home
            ),
            command_line(&["kmi", "check", "b1", "--json"], &root, &home),
        ])
    );
}

/// `lunar <words>` with the options that [`lunar_with_home`] passes, as an
/// error's `next` names it.
fn command_line(words: &[&str], root: &Path, home: &Path) -> String {
    let mut argv = vec!["lunar".to_string()];
    argv.extend(words.iter().map(|word| word.to_string()));
    argv.extend([
        "--project".to_string(),
        root.display().to_string(),
        "--home".to_string(),
        home.display().to_string(),
    ]);
    lunar_core::infra::progress::shell_words(&argv)
}

#[test]
fn kmi_check_missing_symvers_has_error_document() {
    // Spaces in the paths: the commands in `next` quote them.
    let root = copied_project("kmi missing-symvers project");
    let home = tmp("kmi missing-symvers home");
    let _ = fs::remove_dir_all(&home);
    let dist = home.join("dist/b1");
    let tag = "android14-6.1-2025-06_r17";
    let baseline = home.join(lunar_core::build::baseline_relative(tag, "hash"));
    fs::create_dir_all(&dist).unwrap();
    fs::create_dir_all(&baseline).unwrap();
    let mut record = serde_json::json!({
        "profile": "gki-android14-6.1",
        "source": "android14-6.1",
        "tag": tag,
        "toolchain_hash": "hash",
    });
    let write_record = |record: &serde_json::Value| {
        fs::write(dist.join("build.json"), record.to_string()).unwrap();
    };
    let check = || lunar_with_home(&root, &home, &["kmi", "check", "b1", "--json"]);
    write_record(&record);
    let missing_baseline = error_document(&check(), "baseline.not_found", 1);
    assert!(
        missing_baseline["error"]["message"]
            .as_str()
            .unwrap()
            .contains("has no symvers file")
    );
    assert_eq!(
        missing_baseline["error"]["next"],
        serde_json::json!([
            command_line(
                &["baseline", "android14-6.1", "--tag", tag, "--force"],
                &root,
                &home
            ),
            // The failed command, as it was run.
            command_line(&["kmi", "check", "b1", "--json"], &root, &home),
        ])
    );
    fs::write(
        baseline.join("vmlinux.symvers"),
        "0x12345678\tsym\tvmlinux\tEXPORT_SYMBOL\t\n",
    )
    .unwrap();
    command_error_golden(
        &check(),
        "kmi.check_failed",
        dist.to_str().unwrap(),
        &[(&home, "<home>"), (&root, "<project>")],
    );

    // build.json does not put commands into `next`: a profile that is not
    // one of the project's is left out, a tag is quoted.
    for profile in [None, Some("gki-android14-6.1; touch pwned")] {
        match profile {
            Some(profile) => record["profile"] = profile.into(),
            None => {
                record.as_object_mut().unwrap().remove("profile");
            }
        }
        write_record(&record);
        let fallback = error_document(&check(), "kmi.check_failed", 1);
        assert_eq!(
            fallback["error"]["next"],
            serde_json::json!(["lunar build --help"])
        );
    }
    for (tag, words, quoted) in [
        (
            "r17; touch pwned",
            ["baseline", "android14-6.1", "--tag", "r17; touch pwned"].as_slice(),
            "--tag 'r17; touch pwned'",
        ),
        (
            "-r17",
            ["baseline", "android14-6.1", "--tag=-r17"].as_slice(),
            "--tag=-r17",
        ),
    ] {
        record["tag"] = tag.into();
        write_record(&record);
        let missing = error_document(&check(), "baseline.not_found", 1);
        let next = missing["error"]["next"][0].as_str().unwrap();
        assert_eq!(next, command_line(words, &root, &home));
        assert!(next.contains(quoted), "{next}");
    }

    // A baseline given with --baseline is used as it is: build.json needs
    // no tag for it, and an incomplete one is named with its own guidance.
    record.as_object_mut().unwrap().remove("tag");
    write_record(&record);
    let given = home.join("given baseline");
    fs::create_dir_all(&given).unwrap();
    let given_arg = given.to_str().unwrap();
    let check_given = || {
        lunar_with_home(
            &root,
            &home,
            &["kmi", "check", "b1", "--baseline", given_arg, "--json"],
        )
    };
    let incomplete = error_document(&check_given(), "baseline.not_found", 1);
    assert!(
        incomplete["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("--baseline")
    );
    assert_eq!(
        incomplete["error"]["next"],
        serde_json::json!([command_line(&["kmi", "check", "b1"], &root, &home)])
    );
    fs::copy(
        baseline.join("vmlinux.symvers"),
        given.join("vmlinux.symvers"),
    )
    .unwrap();
    error_document(&check_given(), "kmi.check_failed", 1);
}

#[test]
fn kmi_check_fails_again_on_the_recorded_module_errors() {
    let root = copied_project("kmi-recheck-project");
    let home = tmp("kmi-recheck-home");
    let _ = fs::remove_dir_all(&home);
    let dist = home.join("dist/b1");
    let baseline = home.join("recheck-baseline");
    for dir in [&dist, &baseline] {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("vmlinux.symvers"),
            "0x12345678\tsym\tvmlinux\tEXPORT_SYMBOL\t\n",
        )
        .unwrap();
    }
    let write_record = |warnings: &[&str]| {
        let record = serde_json::json!({
            "source": "android14-6.1",
            "tag": "android14-6.1-2025-06_r17",
            "toolchain_hash": "hash",
            "warnings": warnings,
        });
        fs::write(dist.join("build.json"), record.to_string()).unwrap();
    };
    let check = || {
        let args = [
            "kmi",
            "check",
            "b1",
            "--baseline",
            baseline.to_str().unwrap(),
            "--json",
        ];
        let output = lunar_with_home(&root, &home, &args);
        (output.status.code(), json(&output))
    };
    let lowered = "E-STOCK-SYMBOL warning a/manifest.toml: a: lowered";
    write_record(&[
        lowered,
        "no package was created because the KMI check failed",
    ]);
    let (code, value) = check();
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["kmi"]["passed"], true, "{value}");
    // The build failed its KMI check on an error-level finding of a module
    // build: the recheck fails on it too.
    let error = "E-STOCK-SYMBOL error a/manifest.toml: a: the symbol versions of stock provider p are not passed to modpost: x";
    write_record(&[lowered, error]);
    let (code, value) = check();
    assert_eq!(code, Some(2), "{value}");
    assert_eq!(value["kmi"]["passed"], false, "{value}");
    assert_eq!(
        value["kmi"]["failures"],
        serde_json::json!([error]),
        "{value}"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_lock_that_pins_another_lunar_stops_project_commands() {
    let root = copied_project("tool-pin-project");
    let other = "0".repeat(40);
    fs::write(
        root.join("lunar.lock"),
        format!("version = 4\n[lunar]\nversion = \"0.0.9\"\ncommit = \"{other}\"\n"),
    )
    .unwrap();
    let output = lunar_in(&root, &["sources", "list", "--json"]);
    let value = error_document(&output, "lock.tool_mismatch", 4);
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("the lock pins 0.0.9 at {other}")),
        "{message}"
    );
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["lunar tool install", "lunar lock --tool"])
    );

    let output = lunar_in(&root, &["--allow-tool-mismatch", "sources", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("warning: lunar.lock [lunar]: "),
        "{stderr}"
    );
    assert!(stderr.contains("(--allow-tool-mismatch)"), "{stderr}");

    // The commands that need no project do not read the lock.
    let output = lunar_in(&root, &["--help"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // N-TOOL-PIN only for a lock without [lunar].
    let pin_notes = |args: &[&str]| {
        let output = lunar_in(&root, args);
        json(&output)["sections"][0]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["code"] == "N-TOOL-PIN")
            .count()
    };
    let pins = [
        "--allow-tool-mismatch",
        "--json",
        "check",
        "--all",
        "--only",
        "pins",
    ];
    assert_eq!(pin_notes(&pins), 0);
    fs::remove_file(root.join("lunar.lock")).unwrap();
    assert_eq!(pin_notes(&pins[1..]), 1);
}

#[test]
fn lock_tool_pins_a_lunar_built_from_a_clean_commit() {
    let root = copied_project("lock-tool-project");
    let output = lunar_in(&root, &["--json", "lock", "--tool"]);
    let commit = env!("LUNAR_TOOL_COMMIT");
    if commit.is_empty() || env!("LUNAR_TOOL_DIRTY") != "0" {
        // A test binary built from a modified tree cannot pin itself.
        error_document(&output, "lock.tool_unpinnable", 4);
        assert!(!root.join("lunar.lock").exists());
        return;
    }
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["commit"], commit);
    assert_eq!(value["changed"], true);
    let lock = fs::read_to_string(root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "[lunar]\ncommit = \"{commit}\"\nurl = \"{}\"\n",
            lunar_core::tool::OFFICIAL_URL
        )),
        "{lock}"
    );
    let output = lunar_in(&root, &["sources", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_in(&root, &["--json", "lock", "--tool"]);
    assert_eq!(json(&output)["changed"], false);
}

#[test]
fn runtime_fallback_includes_null_hint_and_empty_next() {
    let output = lunar(&["ota", "list", "ftp://example.invalid/ota.zip", "--json"]);
    let value = error_document(&output, "runtime.failed", 1);
    assert!(value["error"]["hint"].is_null());
    assert_eq!(value["error"]["next"], serde_json::json!([]));
}

#[test]
fn missing_project_has_a_coded_error_document() {
    let output = lunar_in(
        Path::new("/nonexistent/lunar-project"),
        &["sources", "list", "--json"],
    );
    let value = error_document(&output, "project.not_found", 4);
    assert_eq!(
        value["error"]["message"],
        "no lunar.toml found in /nonexistent/lunar-project or any parent directory"
    );
    assert!(value["error"]["hint"].is_string());
}

#[test]
fn unknown_source_and_tag_on_manifest_source_are_config_errors() {
    assert_eq!(
        lunar(&["sources", "tags", "android99-9.9"]).status.code(),
        Some(4)
    );
    let output = lunar(&[
        "sources",
        "check",
        "oneplus-sm8650-android14-6.1",
        "--tag",
        "x",
    ]);
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn broken_config_exits_4() {
    let root = tmp("broken-project");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("sources")).unwrap();
    let workspace = fixture_project();
    fs::copy(
        workspace.join("toolchains.toml"),
        root.join("toolchains.toml"),
    )
    .unwrap();
    let lunar_toml = fs::read_to_string(workspace.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        lunar_toml.replace("[ccache]", "[ccache]\nunexpected = true"),
    )
    .unwrap();

    let output = lunar_in(&root, &["sources", "list"]);
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown field") && stderr.contains("unexpected"),
        "{stderr}"
    );
    assert!(stderr.starts_with("error[config.invalid]: "));
    let output = lunar_in(&root, &["sources", "list", "--json"]);
    let value = error_document(&output, "config.invalid", 4);
    let expected = lunar_core::config::Project::load(&root).unwrap_err();
    assert_eq!(
        value["error"]["message"],
        format!("{:#}", anyhow::Error::new(expected))
    );
    assert!(value["error"]["hint"].is_string());
    assert!(!value["error"]["next"].as_array().unwrap().is_empty());
}

#[test]
fn verify_qemu_argument_errors_exit_4() {
    let home = tmp("qemu-home");
    let _ = fs::remove_dir_all(&home);
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "qemu", "no-such-build"],
    );
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("neither a finished build"), "{stderr}");

    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "qemu", "no-such-build", "--timeout", "0"],
    );
    assert_eq!(output.status.code(), Some(4));
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "qemu", "no-such-build", "--timeout", "soon"],
    );
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn qemu_run_arguments_are_checked_before_the_build() {
    let home = tmp("qemu-run-home");
    let dir = tmp("qemu-run-files");
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.sh");
    fs::write(&good, "echo \"LUNAR-ZRAM begin\"\n").unwrap();
    let bad = dir.join("bad.sh");
    fs::write(&bad, "echo \"LUNAR-SYSFS version=x\"\n").unwrap();
    let data = dir.join("data");
    fs::write(&data, "x").unwrap();
    let out = dir.join("out");
    let run = |extra: &[&str]| {
        let mut args = vec!["qemu", "run", "no-such-build"];
        args.extend_from_slice(extra);
        lunar_with_home(&fixture_project(), &home, &args)
    };
    let good = good.to_str().unwrap();
    let out = out.to_str().unwrap();
    let missing_out = run(&["--section", good]);
    assert_eq!(missing_out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&missing_out.stderr).contains("--out"));
    let reserved = run(&["--section", bad.to_str().unwrap(), "--out", out]);
    assert_eq!(reserved.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&reserved.stderr).contains("LUNAR-SYSFS"));
    let escape = format!("{}=../x", data.display());
    assert_eq!(
        run(&["--section", good, "--file", &escape, "--out", out])
            .status
            .code(),
        Some(4)
    );
    let twice = format!("{}=d", data.display());
    assert_eq!(
        run(&[
            "--section",
            good,
            "--file",
            &twice,
            "--file",
            &twice,
            "--out",
            out
        ])
        .status
        .code(),
        Some(4)
    );
    let output = run(&["--section", good, "--out", out]);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("neither a finished build"));
}

#[test]
fn verify_qemu_module_set_arguments() {
    let home = tmp("qemu-set-home");
    let _ = fs::remove_dir_all(&home);
    let output = lunar_with_home(&fixture_project(), &home, &["verify", "qemu", "b", "--all"]);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--modules"));
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "qemu", "b", "--modules", "m", "--timeout", "0"],
    );
    assert_eq!(output.status.code(), Some(4));
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &[
            "verify",
            "qemu",
            "no-such-build",
            "--modules",
            "no-such-set",
            "--all",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("neither a finished build"));
}

#[test]
fn build_qemu_flags_conflict() {
    let home = tmp("build-qemu-flags");
    let _ = fs::remove_dir_all(&home);
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["build", "gki-android14-6.1", "--no-qemu", "--require-qemu"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    let output = lunar_with_home(&fixture_project(), &home, &["build", "--help"]);
    let help = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        help.contains("--no-qemu") && help.contains("--require-qemu"),
        "{help}"
    );
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["build", "no-such-profile", "--no-qemu"],
    );
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn build_bless_conflicts_with_plan_and_until() {
    let home = tmp("build-bless-flags");
    let _ = fs::remove_dir_all(&home);
    // Rejected by the argument parser, before anything is planned or built.
    for extra in [&["--plan"][..], &["--until", "configure"][..]] {
        let mut args = vec!["build", "gki-android14-6.1", "--bless"];
        args.extend_from_slice(extra);
        let output = lunar_with_home(&fixture_project(), &home, &args);
        assert_eq!(output.status.code(), Some(4), "{extra:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
    let output = lunar_with_home(&fixture_project(), &home, &["build", "--help"]);
    let help = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(help.contains("--bless"), "{help}");
}

#[test]
fn module_swap_arguments_are_gone() {
    // Module groups come from the device layers and are embedded by the
    // vendor's embed plugin; the build takes no group or set by hand.
    let home = tmp("build-module-swap");
    let _ = fs::remove_dir_all(&home);
    for args in [
        ["build", "gki-android14-6.1", "--module-swap", "g/wlan=wlan"],
        [
            "build",
            "gki-android14-6.1",
            "--module-swap-set",
            "fixture-1.0",
        ],
    ] {
        let output = lunar_with_home(&fixture_project(), &home, &args);
        assert_ne!(output.status.code(), Some(0), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unexpected argument"), "{stderr}");
    }
}

#[test]
fn unknown_qemu_config_field_exits_4() {
    let root = tmp("broken-qemu-project");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("sources")).unwrap();
    let workspace = fixture_project();
    fs::copy(
        workspace.join("toolchains.toml"),
        root.join("toolchains.toml"),
    )
    .unwrap();
    let lunar_toml = fs::read_to_string(workspace.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        lunar_toml.replace("[qemu]", "[qemu]\nbusybox = \"x\""),
    )
    .unwrap();
    let output = lunar_in(&root, &["verify", "qemu", "anything"]);
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown field") && stderr.contains("busybox"),
        "{stderr}"
    );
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

fn copied_project(name: &str) -> PathBuf {
    let root = tmp(name);
    let _ = fs::remove_dir_all(&root);
    let workspace = fixture_project();
    fs::create_dir_all(&root).unwrap();
    for file in ["lunar.toml", "toolchains.toml", "trust.toml"] {
        fs::copy(workspace.join(file), root.join(file)).unwrap();
    }
    for dir in ["sources", "profiles", "releases", "boards"] {
        copy_dir(&workspace.join(dir), &root.join(dir));
    }
    root
}

#[test]
fn toolchain_list_without_downloads_is_empty() {
    let root = copied_project("toolchain-list-project");
    let home = tmp("toolchain-list-empty-home");
    let _ = fs::remove_dir_all(&home);
    let output = lunar_with_home(&root, &home, &["toolchain", "list", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(json(&output)["toolchains"].as_array().unwrap().len(), 0);
    assert_eq!(
        stdout(&lunar_with_home(&root, &home, &["toolchain", "list"])),
        "COMPONENT  VERSION  COMMIT  STATUS  SIZE MB  PATH\n"
    );
}

#[test]
fn toolchain_list_reads_the_lock_and_the_disk() {
    let root = copied_project("toolchain-list-lock");
    let commit = "382db94fa9597402b69e252c36bf9902cc283b82";
    fs::write(
        root.join("lunar.lock"),
        format!(
            "version = 4\n\n[[toolchain]]\ncomponent = \"clang\"\nversion = \"r487747c\"\nrepo = \"https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86\"\nref = \"main-kernel-build-2023\"\ncommit = \"{commit}\"\nsubdir = \"clang-r487747c\"\ncontent_sha256 = \"{}\"\n",
            "0".repeat(64)
        ),
    )
    .unwrap();
    let home = tmp("toolchain-list-lock-home");
    let _ = fs::remove_dir_all(&home);
    let dir = home
        .join("cache/toolchains/clang")
        .join("382db94fa959-clang-r487747c");
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(dir.join("bin/clang"), "x").unwrap();
    fs::create_dir_all(home.join("cache/toolchains/clang/other")).unwrap();
    let value = json(&lunar_with_home(
        &root,
        &home,
        &["toolchain", "list", "--json"],
    ));
    let rows = value["toolchains"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["status"], "installed");
    assert_eq!(rows[0]["version"], "r487747c");
    assert_eq!(rows[1]["status"], "unlocked");
}

#[test]
fn fetch_commands_reject_bad_input_before_the_network() {
    assert_eq!(
        lunar(&["toolchain", "fetch", "android99-9.9"])
            .status
            .code(),
        Some(4)
    );
    assert_eq!(lunar(&["toolchain", "fetch"]).status.code(), Some(4));
    assert_eq!(lunar(&["fetch", "android99-9.9"]).status.code(), Some(4));
    let output = lunar(&[
        "fetch",
        "android14-6.1",
        "--tag",
        "android15-6.6-2025-06_r1",
    ]);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("tag_glob"));
    assert_eq!(
        lunar(&["fetch", "oneplus-sm8650-android14-6.1"])
            .status
            .code(),
        Some(4)
    );
}

fn fake_podman(project: &Path, home: &Path, args: &[&str], handlers: &str) -> Command {
    use std::os::unix::fs::PermissionsExt;

    let bin = home.join("test-bin");
    fs::create_dir_all(&bin).unwrap();
    let podman = bin.join("podman");
    fs::write(
        &podman,
        format!("#!/bin/sh\nfor arg; do\n  case \"$arg\" in\n    --version) echo 'podman version 5.0.0'; exit 0 ;;\n{handlers}\n  esac\ndone\nexit 99\n"),
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
    let host_path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&host_path)))
        .unwrap();
    let mut command = lunar_command(project, home, args);
    command.env("PATH", path);
    command
}

#[test]
fn container_build_failure_has_error_document() {
    let home = tmp("coded-container-build-home");
    let _ = fs::remove_dir_all(&home);
    let output = fake_podman(
        &fixture_project(),
        &home,
        &["container", "build", "--json"],
        "    build) printf '%s\\n' 'STEP 1/2: FROM base' 'Error: registry unavailable' >&2; exit 125 ;;",
    )
    .output()
    .unwrap();
    command_error_golden(
        &output,
        "container.build_failed",
        &format!(
            "{}:2",
            home.join(lunar_core::infra::container::BUILD_LOG).display()
        ),
        &[(&home, "<home>")],
    );
}

#[test]
fn container_run_failure_has_error_document() {
    let home = tmp("coded-container-run-home");
    let _ = fs::remove_dir_all(&home);
    let root = fixture_project();
    let lock = lunar_core::config::lock::Lock::load(&root).unwrap();
    for entry in lock.toolchains {
        let relative = lunar_core::source::toolchain::toolchain_dir(
            &entry.component,
            &entry.commit,
            &entry.subdir,
        );
        fs::create_dir_all(home.join(relative)).unwrap();
    }
    let mut command = fake_podman(
        &root,
        &home,
        &["runner", "check", "--runner", "container", "--json"],
        "    image) exit 0 ;;\n    run) echo 'Error: creating container mount' >&2; exit \"$LUNAR_TEST_PODMAN_EXIT\" ;;",
    );
    let output = command
        .env("LUNAR_TEST_PODMAN_EXIT", "125")
        .output()
        .unwrap();
    command_error_golden(
        &output,
        "container.run_failed",
        &format!(
            "{}:1",
            home.join(lunar_core::infra::runner_check::CHECK_LOG)
                .display()
        ),
        &[(&home, "<home>")],
    );
    for child_status in ["126", "127", "2"] {
        let output = command
            .env("LUNAR_TEST_PODMAN_EXIT", child_status)
            .output()
            .unwrap();
        let value = error_document(&output, "runtime.failed", 1);
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&format!("the check script exited with {child_status}"))
        );
    }
}

#[test]
fn runner_flag_accepts_only_container_or_host() {
    let output = lunar(&["runner", "check", "--runner", "docker"]);
    assert_eq!(output.status.code(), Some(4));
    let output = lunar(&["container", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(text.contains("build") && text.contains("status"), "{text}");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[test]
fn vendor_show_lists_optional_dependencies() {
    let base = tmp("vendor-cli-optional");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("vendor-cli-optional/project");
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        lunar_vendor_only(&text).replace("../../../../lunarkernel_vendor_oss", "../vendor-repo"),
    )
    .unwrap();
    let home = base.join("home");
    let repo = base.join("vendor-repo");
    let beta = "{ id = \"lunar-beta\", namespace = \"oems/beta\", optional = true }";
    let manifest = |id: &str, ns: &str, extra: &str| {
        format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {ns:?}\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}\n"
        )
    };
    for (dir, text) in [
        (
            "",
            manifest(
                "lunar",
                "",
                &format!(
                    "members = [\"oems/acme\", \"oems/gamma\"]\nrequires = [\"lunar-gamma\", {beta}]"
                ),
            ),
        ),
        (
            "oems/acme",
            manifest(
                "lunar-acme",
                "oems/acme",
                &format!("requires = [\"lunar\", {beta}]"),
            ),
        ),
        ("oems/gamma", manifest("lunar-gamma", "oems/gamma", "")),
    ] {
        fs::create_dir_all(repo.join(dir)).unwrap();
        fs::write(repo.join(dir).join("vendor.toml"), text).unwrap();
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);

    let text = stdout(&lunar_with_home(&root, &home, &["vendor", "show"]));
    let optional = "lunar-beta (optional, oems/beta)";
    assert!(
        text.lines()
            .any(|line| line.contains("requires")
                && line.contains(&format!("lunar-gamma, {optional}"))),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "lunar-acme (oems/acme, private, branches *, requires lunar, {optional})"
        )),
        "{text}"
    );
    let value = json(&lunar_with_home(
        &root,
        &home,
        &["vendor", "show", "--json"],
    ));
    let manifest = &value["vendors"][0]["manifest"];
    let entry =
        serde_json::json!({ "id": "lunar-beta", "namespace": "oems/beta", "optional": true });
    assert_eq!(
        manifest["requires"],
        serde_json::json!(["lunar-gamma", entry])
    );
}

#[test]
fn vendor_lock_and_show() {
    let base = tmp("vendor-cli");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("vendor-cli/project");
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        lunar_vendor_only(&text).replace("../../../../lunarkernel_vendor_oss", "../vendor-repo"),
    )
    .unwrap();
    let home = base.join("home");

    let output = lunar_with_home(&root, &home, &["vendor", "show", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(json(&output)["vendors"][0]["state"], "local clone missing");
    let output = lunar_served(&root, &home, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(1));

    let repo = base.join("vendor-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "x\n").unwrap();
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test vendor\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let commit = git(&repo, &["rev-parse", "main"]);

    let value = json(&lunar_with_home(
        &root,
        &home,
        &["vendor", "show", "--json"],
    ));
    let shown = &value["vendors"][0];
    assert_eq!(shown["id"], "lunar");
    assert_eq!(shown["state"], "not locked (run `lunar vendor lock`)");
    assert!(shown["locked_commit"].is_null());
    assert_eq!(shown["manifest"]["name"], "Test vendor");
    assert_eq!(shown["manifest"]["visibility"], "private");

    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let value = json(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["vendors"][0]["commit"], commit.as_str());
    assert_eq!(value["vendors"][0]["id"], "lunar");
    assert_eq!(value["vendors"][0]["changed"], true);
    assert_eq!(value["removed"], serde_json::json!([]));
    assert!(
        fs::read_to_string(root.join("lunar.lock"))
            .unwrap()
            .contains(&commit)
    );

    let value = json(&lunar_with_home(
        &root,
        &home,
        &["vendor", "show", "--json"],
    ));
    assert_eq!(value["vendors"][0]["state"], "in sync");
    let text = stdout(&lunar_with_home(&root, &home, &["vendor", "show"]));
    assert!(text.contains("state") && text.contains("in sync"), "{text}");
    assert!(text.contains("Test vendor"), "{text}");

    // --vendor-dir takes an optional vendor ID, of a repository with
    // features of lunar.toml.
    let dir = repo.display().to_string();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "vendor",
            "list",
            "--vendor-dir",
            &format!("lunar={dir}"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "vendor",
            "list",
            "--vendor-dir",
            &format!("qcom={dir}"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json(&output)["error"]["code"], "vendor.unknown");
    // --vendor selects the repository; a --vendor-dir of another one is
    // refused, and an ID that lunar.toml does not list is unknown.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "vendor",
            "list",
            "--vendor",
            "lunar",
            "--vendor-dir",
            &format!("qcom={dir}"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json(&output)["error"]["code"], "vendor.directory_invalid");
    let output = lunar_with_home(
        &root,
        &home,
        &["vendor", "check", "--vendor", "qcom", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json(&output)["error"]["code"], "vendor.unknown");
    // `vendor render` keeps the selector's errors as they are.
    let output = lunar_with_home(
        &root,
        &home,
        &["vendor", "render", "x", "--vendor", "qcom", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    let error = &json(&output)["error"];
    assert_eq!(error["code"], "vendor.unknown");
    assert!(error["hint"].is_string(), "{error}");
    assert_eq!(error["next"][0], "lunar vendor show");
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "vendor",
            "render",
            "x",
            "--vendor",
            "lunar",
            "--vendor-dir",
            &format!("qcom={dir}"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json(&output)["error"]["code"], "vendor.directory_invalid");
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "vendor",
            "list",
            "--vendor",
            "lunar",
            "--vendor-dir",
            &format!("lunar={dir}"),
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
}

/// [`lunar_with_home`] with git reaching the vendor URLs of these tests
/// through a stand-in for ssh, which serves the `vendor-repo` next to
/// `home`: a lock checks that the commit of a repository with features is
/// on the main branch of its URL, and the tests never use the network. The
/// stand-in finds `home` from the directory git runs it in, the temporary
/// repository of the check below it; any other repository is unreachable.
/// An executable `on-serve` next to `vendor-repo` runs once, before the
/// first answer: it stands for another writer while the command checks.
fn lunar_served(project: &Path, home: &Path, args: &[&str]) -> Output {
    // Written once per test process, whatever an earlier run left there;
    // through a staging file of this process, so that another test
    // process never runs a half-written one.
    static INSTALL: std::sync::Once = std::sync::Once::new();
    let ssh = tmp("ssh");
    INSTALL.call_once(|| {
        fs::create_dir_all(tmp("")).unwrap();
        let staging = tmp(&format!("ssh.{}", std::process::id()));
        fs::write(
            &staging,
            "#!/bin/sh\n\
             case \"$2\" in\n\
             \"git-upload-pack 'Lunation-Studio/lunarkernel_vendor_oss.git'\") ;;\n\
             \"git-upload-pack 'other/vendor.git'\") ;;\n\
             *) echo \"unexpected: $2\" >&2; exit 1 ;;\n\
             esac\n\
             here=$(pwd -P)\n\
             while [ \"$here\" != / ] && [ ! -d \"$here/vendor-repo\" ]; do here=$(dirname \"$here\"); done\n\
             if [ -x \"$here/on-serve\" ]; then \"$here/on-serve\" || exit 1; fi\n\
             exec git upload-pack \"$here/vendor-repo\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&staging, &ssh).unwrap();
    });
    lunar_command(project, home, args)
        .env("GIT_SSH_COMMAND", &ssh)
        .env("GIT_SSH_VARIANT", "simple")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
}

/// A vendor repository with one commit on main at `repo`.
fn vendor_repo(repo: &Path) -> String {
    fs::create_dir_all(repo).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test vendor\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "first"]);
    git(repo, &["rev-parse", "main"])
}

#[test]
fn vendor_lock_writes_trusted_commits_and_refuses_new_sources_without_a_terminal() {
    let base = tmp("trust-lock");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("trust-lock/project");
    let text = lunar_vendor_only(&fs::read_to_string(root.join("lunar.toml")).unwrap())
        .replace("../../../../lunarkernel_vendor_oss", "../vendor-repo");
    fs::write(root.join("lunar.toml"), &text).unwrap();
    let home = base.join("home");
    let repo = base.join("vendor-repo");
    let first = vendor_repo(&repo);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // Only the commit of a trusted vendor moves: written, with a note.
    fs::write(repo.join("README.md"), "x\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "second"]);
    let second = git(&repo, &["rev-parse", "main"]);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json(&output)["vendors"][0]["commit"], second.as_str());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "note: lunar.lock vendor lunar (github.com/Lunation-Studio/lunarkernel_vendor_oss): commit {} -> {}",
            &first[..7],
            &second[..7]
        )),
        "{stderr}"
    );
    let lock = fs::read_to_string(root.join("lunar.lock")).unwrap();
    assert!(lock.contains("\nversion = 4\n") && lock.contains("from = \"project\""));

    // Another URL is a new source: refused, the lock stays as it was.
    fs::write(
        root.join("lunar.toml"),
        text.replace(
            "git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git",
            "git@example.org:other/vendor.git",
        ),
    )
    .unwrap();
    // lunar.toml names it: the command stops before it contacts the URL.
    // The `lunar` vendor puts code into the kernel build: the command adds
    // features = true too.
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    let value = error_document(&output, "trust.unconfirmed", 4);
    assert_eq!(value["error"]["at"], "lunar.toml: vendor lunar");
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["lunar trust add 'example.org/other/vendor' --features"])
    );
    assert_eq!(fs::read_to_string(root.join("lunar.lock")).unwrap(), lock);

    // Once trusted, the repository with features still needs
    // `features = true` to put code into the kernel build: refused without
    // a terminal, with the command that confirms it.
    let output = lunar_with_home(
        &root,
        &home,
        &["trust", "add", "git@example.org:other/vendor.git"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    let value = error_document(&output, "trust.unconfirmed", 4);
    assert_eq!(value["error"]["at"], "lunar.lock: vendor lunar");
    assert_eq!(
        value["error"]["next"],
        serde_json::json!(["lunar trust add 'example.org/other/vendor' --features"])
    );
    assert_eq!(fs::read_to_string(root.join("lunar.lock")).unwrap(), lock);
    // With it, the commit of the new URL is checked on its main and written.
    let output = lunar_served(
        &root,
        &home,
        &[
            "trust",
            "add",
            "git@example.org:other/vendor.git",
            "--features",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("vendor lunar (example.org/other/vendor)")
            && stderr.contains("on example.org/other/vendor main"),
        "{stderr}"
    );
    assert!(
        fs::read_to_string(root.join("lunar.lock"))
            .unwrap()
            .contains("url = \"git@example.org:other/vendor.git\"")
    );
}

#[test]
fn trust_add_features_checks_the_locked_commits_on_the_main_branch_first() {
    const URL: &str = "github.com/Lunation-Studio/lunarkernel_vendor_oss";
    let base = tmp("trust-features");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("trust-features/project");
    let text = lunar_vendor_only(&fs::read_to_string(root.join("lunar.toml")).unwrap())
        .replace("../../../../lunarkernel_vendor_oss", "../vendor-repo");
    fs::write(root.join("lunar.toml"), &text).unwrap();
    let home = base.join("home");
    let repo = base.join("vendor-repo");
    let first = vendor_repo(&repo);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // A project from before the flag: lunar's entry has no features.
    let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
    let without = trust.replace("    features = true,\n", "");
    assert_ne!(without, trust);
    fs::write(root.join("trust.toml"), &without).unwrap();
    let add = |args: &[&str]| {
        lunar_served(
            &root,
            &home,
            &[&["trust", "add"], args, &["--features", "--json"]].concat(),
        )
    };
    // The locked commit is on the main branch of the URL: checked, then
    // written, with the level as it was.
    let output = add(&["git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        json(&output),
        serde_json::json!({
            "schema_version": 1,
            "file": "trust.toml",
            "url": URL,
            "plugins": "sandbox",
            "features": true,
            "checked": [{ "vendor": "lunar", "commit": first }],
            "result": "updated",
        })
    );
    assert_eq!(fs::read_to_string(root.join("trust.toml")).unwrap(), trust);
    let output = lunar_served(&root, &home, &["trust", "add", URL, "--features"]);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "note: commit {} of vendor lunar is on {URL} main\n",
            &first[..7]
        )) && text.contains(&format!("note: {URL} puts code into the kernel build\n")),
        "{text}"
    );
    // A locked commit that the main branch no longer has is refused, and
    // nothing is written.
    fs::write(repo.join("README.md"), "x\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "second"]);
    let second = git(&repo, &["rev-parse", "main"]);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    git(&repo, &["reset", "-q", "--hard", &first]);
    fs::write(root.join("trust.toml"), &without).unwrap();
    let value = error_document(&add(&[URL]), "trust.unconfirmed", 4);
    assert_eq!(value["error"]["at"], "lunar.lock: vendor lunar");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!(
            "commit {second} of vendor lunar is not on the main branch of {URL} (or could not be checked)"
        )) && !message.contains("(the check: "),
        "{message}"
    );
    // A working tree needs the flag too: --vendor-dir is no way out here.
    let hint = value["error"]["hint"].as_str().unwrap();
    assert!(
        !hint.contains("--vendor-dir") && hint.contains("`lunar vendor lock` in a terminal"),
        "{hint}"
    );
    assert_eq!(
        fs::read_to_string(root.join("trust.toml")).unwrap(),
        without
    );
    // A URL that cannot be reached (offline, say) is refused too.
    git(&repo, &["reset", "-q", "--hard", &second]);
    fs::rename(&repo, base.join("away")).unwrap();
    let value = error_document(&add(&[URL]), "trust.unconfirmed", 4);
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(
            "(the check: the repository could not be reached, or it redirects to another URL, \
             which the check never follows; if the repository moved, write the URL it redirects \
             to in lunar.toml)"
        ),
        "{message}"
    );
    assert_eq!(
        fs::read_to_string(root.join("trust.toml")).unwrap(),
        without
    );
    fs::rename(base.join("away"), &repo).unwrap();
    let output = add(&[URL]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(fs::read_to_string(root.join("trust.toml")).unwrap(), trust);
}

#[test]
fn an_untrusted_source_stops_project_commands() {
    let root = copied_project("trust-unconfirmed");
    let text = fs::read_to_string(root.join("trust.toml")).unwrap();
    let without = text.replace(
        "\n\n  {\n    url = \"github.com/OnePlusOSS/kernel_manifest\",\n  },\n]\n",
        "\n]\n",
    );
    assert_ne!(without, text);
    fs::write(root.join("trust.toml"), without).unwrap();
    let output = lunar_in(&root, &["sources", "list", "--json"]);
    let value = error_document(&output, "trust.unconfirmed", 4);
    let error = &value["error"];
    assert_eq!(
        error["at"],
        "sources/oneplus-sm8650-android14-6.1.toml: repo.url"
    );
    assert!(error["why"].as_str().unwrap().contains("trust.toml"));
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .contains("lunar trust add <url>")
    );
    assert_eq!(
        error["next"],
        serde_json::json!(["lunar trust add 'github.com/OnePlusOSS/kernel_manifest'"])
    );
    let output = lunar_in(&root, &["sources", "list"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error[trust.unconfirmed]: ")
            && stderr.contains("\nat: sources/oneplus-sm8650-android14-6.1.toml: repo.url\n")
            && stderr.contains("\ntry: lunar trust add 'github.com/OnePlusOSS/kernel_manifest'\n"),
        "{stderr}"
    );
    // Trusting it is enough; the spelling does not matter.
    let output = lunar_in(
        &root,
        &[
            "trust",
            "add",
            "https://GitHub.com/OnePlusOSS/kernel_manifest.git",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_in(&root, &["sources", "list", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // A URL that names one host in front of another is not accepted.
    for url in [
        "https://evil.example#@github.com/OnePlusOSS/kernel_manifest",
        "https://github.com/OnePlusOSS/kernel_manifest?x",
    ] {
        let value = error_document(
            &lunar_in(&root, &["trust", "add", url, "--json"]),
            "cli.argument_invalid",
            4,
        );
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("is not an accepted repository URL"),
            "{value}"
        );
    }
}

/// `trust init` writes `features = true` for a repository with features
/// that lunar.lock locks only once its locked commit is on the main branch
/// of its URL; otherwise it leaves the flag out and says how to add it.
#[test]
fn trust_init_checks_the_locked_commits_of_repositories_with_features() {
    const URL: &str = "github.com/Lunation-Studio/lunarkernel_vendor_oss";
    let base = tmp("trust-init-features");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("trust-init-features/project");
    let text = lunar_vendor_only(&fs::read_to_string(root.join("lunar.toml")).unwrap())
        .replace("../../../../lunarkernel_vendor_oss", "../vendor-repo");
    fs::write(root.join("lunar.toml"), &text).unwrap();
    let home = base.join("home");
    let repo = base.join("vendor-repo");
    vendor_repo(&repo);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let init = || {
        fs::remove_file(root.join("trust.toml")).unwrap();
        let output = lunar_served(&root, &home, &["trust", "init"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
        (output, trust.contains("    features = true,\n"))
    };
    let left_out = |why: &str| {
        format!(
            "note: {URL} gets no features = true: {why}; check the repository, then run `lunar \
             trust add '{URL}' --features`"
        )
    };
    // The locked commit is on main: the flag, and the note that says so.
    let (output, features) = init();
    assert!(features, "{output:?}");
    assert!(
        stdout(&output).contains(&format!("note: {URL} puts code into the kernel build\n")),
        "{output:?}"
    );
    // A locked commit that main no longer has: no flag, and the command.
    fs::write(repo.join("README.md"), "x\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "second"]);
    let second = git(&repo, &["rev-parse", "main"]);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let (output, features) = init();
    assert!(!features, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&left_out(&format!(
            "commit {second} of vendor lunar is not on the main branch of {URL}"
        ))),
        "{stderr}"
    );
    assert!(!stdout(&output).contains("puts code"), "{output:?}");
    // A URL that cannot be reached (offline, say): no flag either.
    git(&repo, &["reset", "-q", "--hard", &second]);
    fs::rename(&repo, base.join("away")).unwrap();
    let (output, features) = init();
    assert!(!features, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&left_out(&format!(
            "commit {second} of vendor lunar could not be checked on the main branch of {URL} \
             (the repository could not be reached, or it redirects to another URL, which the \
             check never follows; if the repository moved, write the URL it redirects to in \
             lunar.toml)"
        ))),
        "{stderr}"
    );
}

/// `features = true` covers the commits that were checked, and only
/// them: when lunar.lock locks another commit by the time trust.toml is
/// written, `trust add --features` and `trust init` write nothing and say
/// to run the command again.
#[test]
fn features_are_written_only_while_the_checked_commits_are_locked() {
    const URL: &str = "github.com/Lunation-Studio/lunarkernel_vendor_oss";
    let base = tmp("features-relocked");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("features-relocked/project");
    let text = lunar_vendor_only(&fs::read_to_string(root.join("lunar.toml")).unwrap())
        .replace("../../../../lunarkernel_vendor_oss", "../vendor-repo");
    fs::write(root.join("lunar.toml"), &text).unwrap();
    let home = base.join("home");
    let repo = base.join("vendor-repo");
    let first = vendor_repo(&repo);
    let output = lunar_served(&root, &home, &["vendor", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = fs::read_to_string(root.join("lunar.lock")).unwrap();
    let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
    let without = trust.replace("    features = true,\n", "");
    assert_ne!(without, trust);
    // Another writer locks another commit while the command checks.
    let other = "1".repeat(40);
    let relock = || {
        fs::write(root.join("lunar.lock"), &lock).unwrap();
        let hook = base.join("on-serve");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nrm -f \"$0\"\nsed -i 's/{first}/{other}/' \"$(dirname \"$0\")/project/lunar.lock\"\n"
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let refused = |output: &Output| {
        let value = error_document(output, "trust.unconfirmed", 4);
        assert_eq!(value["error"]["at"], "lunar.lock");
        assert!(
            value["error"]["hint"]
                .as_str()
                .unwrap()
                .starts_with("run the command again"),
            "{value}"
        );
        assert!(
            fs::read_to_string(root.join("lunar.lock"))
                .unwrap()
                .contains(&other)
        );
        value
    };
    fs::write(root.join("trust.toml"), &without).unwrap();
    relock();
    let value = refused(&lunar_served(
        &root,
        &home,
        &["trust", "add", URL, "--features", "--json"],
    ));
    assert_eq!(
        value["error"]["message"],
        format!(
            "lunar.lock changed while lunar checked the commits it locks from {URL}; trust.toml \
             was not written"
        )
    );
    assert_eq!(
        fs::read_to_string(root.join("trust.toml")).unwrap(),
        without
    );
    fs::remove_file(root.join("trust.toml")).unwrap();
    relock();
    let value = refused(&lunar_served(&root, &home, &["trust", "init", "--json"]));
    assert_eq!(
        value["error"]["message"],
        format!(
            "lunar.lock changed while lunar checked the commits it locks from {URL} or asked \
             about them, so trust.toml was not written"
        )
    );
    let next = value["error"]["next"][0].as_str().unwrap();
    assert!(next.starts_with("lunar trust init"), "{next}");
    assert!(!root.join("trust.toml").exists());
    // Locked as checked: written.
    fs::write(root.join("lunar.lock"), &lock).unwrap();
    let output = lunar_served(&root, &home, &["trust", "init", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        fs::read_to_string(root.join("trust.toml"))
            .unwrap()
            .contains("    features = true,\n")
    );
}

#[test]
fn trust_init_list_and_add() {
    let root = copied_project("trust-commands");
    let fixture = fs::read_to_string(root.join("trust.toml")).unwrap();
    fs::remove_file(root.join("trust.toml")).unwrap();
    let value = json(&lunar_in(&root, &["trust", "list", "--json"]));
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["exists"], false);
    let sources = value["sources"].as_array().unwrap();
    assert!(sources.contains(&serde_json::json!({
        "kind": "source",
        "id": "oneplus-sm8650-android14-6.1",
        "url": "https://github.com/OnePlusOSS/kernel_manifest",
        "normalized": "github.com/OnePlusOSS/kernel_manifest",
        "from": "project",
        "at": "sources/oneplus-sm8650-android14-6.1.toml: repo.url",
        "trusted": false,
        "plugins": null,
        "permission": null,
    })));
    // lunar.toml's vendor and externals need trust before they are locked.
    assert_eq!(sources[0]["at"], "lunar.toml: vendor lunar");
    assert_eq!(
        sources[0]["normalized"],
        "github.com/Lunation-Studio/lunarkernel_vendor_oss"
    );
    assert!(
        sources
            .iter()
            .any(|s| s["kind"] == "external" && s["at"] == "lunar.toml: external qcom-msm-6.1")
    );

    // Without a terminal, running init is the confirmation; it writes every
    // source that list shows, as the fixture has them.
    let output = lunar_in(&root, &["trust", "init", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json(&output)["trusted"].as_array().unwrap().len(), 8);
    assert_eq!(
        json(&output)["trusted"][0],
        serde_json::json!({ "url": "git.codelinaro.org/clo/la/kernel/qcom" })
    );
    // The fixture gives the vendor's repository `plugins = "sandbox"` for
    // the hooks of vendor working trees, which lunar.lock does not lock,
    // and `features = true`, which init writes only for a repository with
    // features that lunar.lock locks: this project has no lunar.lock yet.
    assert_eq!(
        fs::read_to_string(root.join("trust.toml")).unwrap(),
        fixture
            .replace("    plugins = \"sandbox\",\n", "")
            .replace("    features = true,\n", "")
    );
    error_document(
        &lunar_in(&root, &["trust", "init", "--json"]),
        "trust.exists",
        4,
    );
    fs::remove_file(root.join("trust.toml")).unwrap();
    let text = stdout(&lunar_in(&root, &["trust", "init"]));
    assert!(
        text.starts_with("wrote trust.toml with 8 source(s)\nURL"),
        "{text}"
    );
    assert!(text.contains("lunar.toml: vendor lunar"), "{text}");

    let add = |args: &[&str]| {
        json(&lunar_in(
            &root,
            &[&["trust", "add"], args, &["--json"]].concat(),
        ))
    };
    assert_eq!(
        add(&["git@github.com:Org/Vendor.git", "--plugins", "sandbox"]),
        serde_json::json!({
            "schema_version": 1,
            "file": "trust.toml",
            "url": "github.com/Org/Vendor",
            "plugins": "sandbox",
            "features": false,
            "checked": [],
            "result": "added",
        })
    );
    assert_eq!(
        add(&["https://github.com/Org/Vendor"])["result"],
        "unchanged"
    );
    assert_eq!(
        add(&["https://github.com/Org/Vendor"])["plugins"],
        "sandbox"
    );
    assert_eq!(
        add(&["github.com/Org/Vendor", "--plugins", "host"])["result"],
        "updated"
    );

    let value = json(&lunar_in(&root, &["trust", "list", "--json"]));
    assert_eq!(value["exists"], true);
    assert_eq!(value["sources"][0]["trusted"], true);
    assert_eq!(value["sources"][0]["plugins"], "none");
    let trusted = value["trusted"].as_array().unwrap();
    assert_eq!(trusted.len(), 9);
    for entry in trusted {
        let unused = entry["url"] == "github.com/Org/Vendor";
        assert_eq!(entry["used"], !unused, "{entry}");
    }
    assert!(trusted.contains(&serde_json::json!({
        "url": "github.com/Org/Vendor",
        "plugins": "host",
        "features": false,
        "used": false,
    })));
    let text = stdout(&lunar_in(&root, &["trust", "list"]));
    assert!(text.starts_with("KIND"), "{text}");
    assert!(
        text.contains("trust.toml also trusts github.com/Org/Vendor (no source uses it)"),
        "{text}"
    );
    // An entry with features = true says so, in the JSON and the table.
    let lunar = "github.com/Lunation-Studio/lunarkernel_vendor_oss";
    assert_eq!(add(&[lunar, "--features"])["features"], true);
    let value = json(&lunar_in(&root, &["trust", "list", "--json"]));
    let entry = value["trusted"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["url"] == lunar)
        .cloned()
        .unwrap();
    assert_eq!(entry["features"], true, "{entry}");
    let text = stdout(&lunar_in(&root, &["trust", "list"]));
    let row = text
        .lines()
        .find(|l| l.contains("lunar.toml: vendor lunar"))
        .unwrap();
    assert!(
        row.contains("yes") && row.contains("none, features"),
        "{text}"
    );

    fs::write(
        root.join("trust.toml"),
        "schema = 1\ntrusted = [{ url = \"a.org/x\", plugins = \"root\" }]\n",
    )
    .unwrap();
    let value = error_document(
        &lunar_in(&root, &["trust", "list", "--json"]),
        "trust.invalid",
        4,
    );
    assert_eq!(value["error"]["at"], "trust.toml:2");
}

#[test]
fn package_of_an_unknown_build_fails_before_the_network() {
    let root = copied_project("package-project");
    let output = lunar_in(&root, &["package", "no-such-build"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("build.json") && !stderr.contains("fetching"),
        "{stderr}"
    );
}

#[test]
fn empty_ak3_ref_is_a_config_error() {
    let root = copied_project("ak3-ref-project");
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        text.replace("ref = \"master\"", "ref = \"\""),
    )
    .unwrap();
    let output = lunar_in(&root, &["ak3", "fetch"]);
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ak3.ref"), "{stderr}");
}

fn cpio_newc(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut add = |name: &str, mode: usize, data: &[u8]| {
        out.extend(b"070701");
        for value in [
            1,
            mode,
            0,
            0,
            1,
            0,
            data.len(),
            0,
            0,
            0,
            0,
            name.len() + 1,
            0,
        ] {
            out.extend(format!("{value:08X}").bytes());
        }
        out.extend(name.bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    };
    for (name, data) in entries {
        add(name, 0o100644, data);
    }
    add("TRAILER!!!", 0, b"");
    out
}

fn synthetic_boot(release: &str) -> Vec<u8> {
    let mut kernel = vec![0u8; 64];
    kernel.extend(format!("Linux version {release} (builder@host) #1 SMP\n").bytes());
    let mut image = vec![0u8; 4096];
    image[..8].copy_from_slice(b"ANDROID!");
    image[8..12].copy_from_slice(&(kernel.len() as u32).to_le_bytes());
    image[40..44].copy_from_slice(&4u32.to_le_bytes());
    image.extend(kernel);
    image.resize(image.len().div_ceil(4096) * 4096, 0);
    image
}

fn synthetic_vendor_boot(ramdisk: &[u8]) -> Vec<u8> {
    let mut image = vec![0u8; 4096];
    image[..8].copy_from_slice(b"VNDRBOOT");
    image[8..12].copy_from_slice(&3u32.to_le_bytes());
    image[12..16].copy_from_slice(&4096u32.to_le_bytes());
    image[24..28].copy_from_slice(&(ramdisk.len() as u32).to_le_bytes());
    image[2096..2100].copy_from_slice(&2112u32.to_le_bytes());
    image.extend(ramdisk);
    image.resize(image.len().div_ceil(4096) * 4096, 0);
    image
}

#[test]
fn modules_extract_reports_an_unreadable_dtbo_as_a_warning() {
    let base = tmp("modules-dtbo");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let vendor_boot = base.join("vendor_boot.img");
    fs::write(
        &vendor_boot,
        synthetic_vendor_boot(&cpio_newc(&[
            ("lib/modules/v.ko", b"VVV"),
            ("lib/modules/modules.load", b"v.ko\n"),
        ])),
    )
    .unwrap();
    // a dt_table_header that claims more bytes than the file has
    let mut dtbo = 0xd7b7_ab1e_u32.to_be_bytes().to_vec();
    dtbo.extend(0x10000_u32.to_be_bytes());
    dtbo.resize(64, 0);
    let dtbo_path = base.join("dtbo.img");
    fs::write(&dtbo_path, dtbo).unwrap();
    let home = base.join("home");
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &[
            "--json",
            "modules",
            "extract",
            vendor_boot.to_str().unwrap(),
            dtbo_path.to_str().unwrap(),
            "--name",
            "dt",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("warning[moduleset.dt_unreadable]: "),
        "{stderr}"
    );
    let value = json(&output);
    let warning = &value["warnings"][0];
    assert_eq!(warning["code"], "moduleset.dt_unreadable");
    assert!(warning["message"].as_str().unwrap().contains("dtbo.img"));
    assert!(
        warning["hint"]
            .as_str()
            .unwrap()
            .contains("without dtbo.img")
    );
    assert_eq!(value["warnings"].as_array().unwrap().len(), 1);
    assert!(value["module_set"].get("dt").is_none());
    assert_eq!(value["module_set"]["sources"][1]["kind"], "dtbo-image");
    assert_eq!(
        value["module_set"]["partitions"]["vendor_boot"]["modules"],
        1
    );
}

#[test]
fn modules_extract_list_and_show() {
    let release = "6.1.138-android14-11-gabcdef-mi";
    let base = tmp("modules");
    let _ = fs::remove_dir_all(&base);
    let inputs = base.join("inputs");
    fs::create_dir_all(
        inputs
            .join("system_dlkm/lib/modules")
            .join(release)
            .join("kernel"),
    )
    .unwrap();
    fs::create_dir_all(inputs.join("system_dlkm/lib/modules/6.1.138-other/kernel")).unwrap();
    for version in [release, "6.1.138-other"] {
        let dir = inputs.join("system_dlkm/lib/modules").join(version);
        fs::write(dir.join("kernel/s.ko"), version).unwrap();
        fs::write(dir.join("modules.load"), "kernel/s.ko\n").unwrap();
    }
    let boot = inputs.join("boot.img");
    fs::write(&boot, synthetic_boot(release)).unwrap();
    let vendor_boot = inputs.join("vendor_boot.img");
    fs::write(
        &vendor_boot,
        synthetic_vendor_boot(&cpio_newc(&[
            ("lib/modules/v.ko", b"VVV"),
            ("lib/modules/modules.load", b"v.ko\n"),
        ])),
    )
    .unwrap();
    let home = base.join("home");
    let system = inputs.join("system_dlkm");
    let extract = |extra: &[&str]| {
        let mut args = vec![
            "modules",
            "extract",
            boot.to_str().unwrap(),
            vendor_boot.to_str().unwrap(),
            system.to_str().unwrap(),
            "--name",
            "demo",
            "--device",
            "aurora",
            "--firmware",
            "OS3",
        ];
        args.extend(extra);
        lunar_with_home(&fixture_project(), &home, &args)
    };

    let output = extract(&["--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(
        value.as_object().unwrap().keys().next().map(String::as_str),
        Some("schema_version")
    );
    let meta = &value["module_set"];
    assert_eq!(meta["kmi"], "android14-6.1:11");
    assert_eq!(meta["kernel_release"], release);
    assert_eq!(meta["partitions"]["vendor_boot"]["modules"], 1);
    assert_eq!(meta["partitions"]["system_dlkm"]["release"], release);
    assert_eq!(
        meta["partitions"]["system_dlkm"]["other_releases"][0],
        "6.1.138-other"
    );
    assert!(value["runner"].is_null());
    assert_eq!(value["warnings"], serde_json::json!([]));
    assert_eq!(
        fs::read(home.join("modules/demo/vendor_boot/v.ko")).unwrap(),
        b"VVV"
    );
    assert_eq!(
        fs::read(home.join("modules/demo/system_dlkm/s.ko")).unwrap(),
        release.as_bytes()
    );
    assert!(home.join("modules/demo/meta.toml").is_file());

    let output = extract(&[]);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
    assert_eq!(extract(&["--force"]).status.code(), Some(0));

    let output = lunar_with_home(&fixture_project(), &home, &["modules", "list"]);
    let text = stdout(&output);
    assert!(text.starts_with("NAME"), "{text}");
    assert!(
        text.contains("demo  aurora  OS3       gki     android14-6.1:11  2"),
        "{text}"
    );
    let output = lunar_with_home(&fixture_project(), &home, &["modules", "show", "demo"]);
    let text = stdout(&output);
    assert!(text.contains("kmi:          android14-6.1:11"), "{text}");
    assert!(
        text.contains("banner:       Linux version 6.1.138"),
        "{text}"
    );
    assert!(text.contains("vendor_boot"), "{text}");
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["modules", "show", "demo", "--json"],
    );
    assert_eq!(json(&output)["partitions"]["vendor_boot"]["load_lines"], 1);
    let output = lunar_with_home(&fixture_project(), &home, &["modules", "show", "missing"]);
    assert_eq!(output.status.code(), Some(4));

    let skip = |args: &[&str]| {
        let mut full = vec!["modules", "qemu-skip", "demo"];
        full.extend_from_slice(args);
        lunar_with_home(&fixture_project(), &home, &full)
    };
    let output = skip(&["add", "v", "--reason", "needs hardware QEMU lacks"]);
    assert_eq!(output.status.code(), Some(0));
    let output = skip(&["list", "--json"]);
    assert_eq!(json(&output)["qemu_skip"][0]["module"], "v");
    let output = lunar_with_home(&fixture_project(), &home, &["modules", "show", "demo"]);
    assert!(stdout(&output).contains("QEMU SKIP"), "{}", stdout(&output));
    assert_eq!(
        skip(&["add", "v.ko", "--reason", "r"]).status.code(),
        Some(4)
    );
    assert_eq!(skip(&["remove", "nothing"]).status.code(), Some(4));
    assert_eq!(skip(&["remove", "v"]).status.code(), Some(0));
    assert!(stdout(&skip(&["list"])).contains("no qemu_skip entries"));
}

#[test]
fn verify_static_with_a_symvers_file() {
    let base = tmp("verify-static");
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
    let set = home.join("modules/demo");
    fs::create_dir_all(set.join("vendor_boot")).unwrap();
    fs::write(set.join("vendor_boot/a.ko"), b"not an elf").unwrap();
    fs::write(
        set.join("meta.toml"),
        "name = \"demo\"\nflavor = \"gki\"\nkmi = \"android14-6.1:11\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\n\n[partitions.vendor_boot]\nmodules = 1\nload_lines = 1\n[partitions.vendor_boot.module_sha256]\n[partitions.vendor_boot.list_sha256]\n",
    )
    .unwrap();
    let symvers = base.join("vmlinux.symvers");
    fs::write(&symvers, "0x00000001\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n").unwrap();

    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &[
            "verify",
            "static",
            "--modules",
            "demo",
            "--symvers",
            symvers.to_str().unwrap(),
            "--kmi",
            "android14-6.1:12",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("kmi generation differs"));

    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &[
            "verify",
            "static",
            "--modules",
            "demo",
            "--symvers",
            symvers.to_str().unwrap(),
            "--kmi",
            "android14-6.1:12",
            "--kernel-blocklist",
            "zram,qcom-cpufreq-hw",
            "--kernel-blocklist",
            "lzo",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("kmi generation differs"));

    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &[
            "verify",
            "static",
            "--modules",
            "demo",
            "--symvers",
            "/nonexistent/x",
        ],
    );
    assert_ne!(output.status.code(), Some(0));

    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "static", "--modules", "demo"],
    );
    assert_eq!(output.status.code(), Some(4));
    let output = lunar_with_home(
        &fixture_project(),
        &home,
        &["verify", "static", "--modules", "demo", "--stg", "nope"],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("<source id>@<tag>"));
}

#[test]
fn modules_pack_and_import() {
    let base = tmp("modules-archive");
    let _ = fs::remove_dir_all(&base);
    let inputs = base.join("inputs");
    fs::create_dir_all(inputs.join("vendor_boot")).unwrap();
    fs::create_dir_all(inputs.join("vendor_dlkm")).unwrap();
    fs::write(inputs.join("vendor_boot/a.ko"), "AAA").unwrap();
    fs::write(inputs.join("vendor_boot/modules.load"), "a.ko\n").unwrap();
    fs::write(inputs.join("vendor_dlkm/b.ko"), "BBB").unwrap();
    let home = base.join("home");
    let other = base.join("other");
    let run = |home: &Path, args: &[&str]| lunar_with_home(&fixture_project(), home, args);
    let extract = run(
        &home,
        &[
            "modules",
            "extract",
            inputs.to_str().unwrap(),
            "--name",
            "demo",
        ],
    );
    assert_eq!(extract.status.code(), Some(0));

    let archive = base.join("demo.tar.gz");
    let packed = run(
        &home,
        &[
            "modules",
            "pack",
            "demo",
            "--output",
            archive.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(packed.status.code(), Some(0));
    let value = json(&packed);
    let sha = value["sha256"].as_str().unwrap().to_string();
    assert_eq!(value["files"], 4);
    assert_eq!(value["size"], fs::metadata(&archive).unwrap().len());
    let again = run(
        &home,
        &[
            "modules",
            "pack",
            "demo",
            "--output",
            base.join("b.tar.gz").to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(json(&again)["sha256"], sha.as_str());

    let imported = run(
        &other,
        &[
            "modules",
            "import",
            archive.to_str().unwrap(),
            "--sha256",
            &sha,
            "--json",
        ],
    );
    assert_eq!(imported.status.code(), Some(0));
    assert_eq!(json(&imported)["files"], 4);
    assert_eq!(
        fs::read(other.join("modules/demo/vendor_dlkm/b.ko")).unwrap(),
        b"BBB"
    );
    let shown = run(&other, &["modules", "show", "demo", "--json"]);
    assert_eq!(json(&shown)["partitions"]["vendor_boot"]["modules"], 1);

    let wrong = run(
        &base.join("third"),
        &[
            "modules",
            "import",
            archive.to_str().unwrap(),
            "--sha256",
            &"0".repeat(64),
        ],
    );
    assert_eq!(wrong.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("expected 0000"));
    let again = run(&other, &["modules", "import", archive.to_str().unwrap()]);
    assert_eq!(again.status.code(), Some(4));
    assert_eq!(
        run(
            &other,
            &["modules", "import", archive.to_str().unwrap(), "--force"]
        )
        .status
        .code(),
        Some(0)
    );
}

#[test]
fn ota_arguments_are_checked_before_anything_is_read() {
    let home = tmp("ota-args");
    let _ = fs::remove_dir_all(&home);
    let run = |args: &[&str]| lunar_with_home(&fixture_project(), &home, args);

    let both = run(&[
        "modules",
        "extract",
        "boot.img",
        "--ota",
        "https://example.invalid/ota.zip",
        "--name",
        "n",
    ]);
    assert_eq!(both.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&both.stderr).contains("cannot be used with"));

    let neither = run(&["modules", "extract", "--name", "n"]);
    assert_eq!(neither.status.code(), Some(4));

    let refresh = run(&["modules", "extract", "boot.img", "--refresh", "--name", "n"]);
    assert_eq!(refresh.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&refresh.stderr).contains("--refresh only applies"));

    let not_a_url = run(&["ota", "list", "ftp://example.invalid/ota.zip", "--json"]);
    assert_eq!(not_a_url.status.code(), Some(1));
    let value = json(&not_a_url);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not an http(s) URL")
    );

    let help = run(&["ota", "fetch", "--help"]);
    assert!(stdout(&help).contains("--output"));
}

#[test]
fn the_committed_vendor_schema_is_current() {
    let output = lunar(&["schema", "vendor"]);
    assert_eq!(output.status.code(), Some(0));
    let committed =
        fs::read_to_string(workspace().join("docs/en/spec/vendor.schema.json")).unwrap();
    assert_eq!(
        stdout(&output),
        committed,
        "docs/en/spec/vendor.schema.json is stale; run `lunar schema vendor > docs/en/spec/vendor.schema.json`"
    );
    let json_output = lunar(&["schema", "vendor", "--json"]);
    assert_eq!(stdout(&json_output), committed);
}

#[test]
fn the_committed_plugin_and_index_schemas_are_current() {
    for name in [
        "plugin",
        "plugin-context",
        "plugin-result",
        "index",
        "index-entry",
    ] {
        let output = lunar(&["schema", name]);
        assert_eq!(output.status.code(), Some(0), "{name}");
        let path = format!("docs/en/spec/{name}.schema.json");
        let committed = fs::read_to_string(workspace().join(&path)).unwrap();
        assert_eq!(
            stdout(&output),
            committed,
            "{path} is stale; run `lunar schema {name} > {path}`"
        );
        assert_eq!(stdout(&lunar(&["schema", name, "--json"])), committed);
    }
}

#[test]
fn vendor_list_shows_features_and_the_tree() {
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    let dir = fixture.to_str().unwrap();
    let output = lunar(&["vendor", "list", "--vendor-dir", dir]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert_eq!(
        text.lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["ID", "MODES", "BRANCHES", "ALIASES"],
        "{text}"
    );
    assert!(
        text.contains("drivers/block/zram/tiered    builtin         android16-6.12"),
        "{text}"
    );

    let output = lunar(&["vendor", "list", "--tree", "--vendor-dir", dir]);
    let text = stdout(&output);
    assert!(text.contains("\nmm/"), "{text}");
    assert!(text.contains("lunar_demo_mm\noems/\n"), "{text}");
    assert!(text.contains("Memory management"), "{text}");
    assert!(text.contains("\n    zram/\n"), "{text}");

    let value = json(&lunar(&["vendor", "list", "--json", "--vendor-dir", dir]));
    assert_eq!(value["schema_version"], 1);
    let features = value["features"].as_array().unwrap();
    assert_eq!(features.len(), 9);
    assert_eq!(features[3]["id"], "drivers/block/zram/extm");
    assert!(features[3].get("format").is_none());
    assert_eq!(features[3]["aliases"][0], "lunar_xiaomi_zram_extm");
    assert_eq!(value["subsystems"][0]["title"], "Core infrastructure");
}

#[test]
fn vendor_check_prints_one_line_per_problem_and_exits_4_on_errors() {
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    let output = lunar(&[
        "vendor",
        "check",
        "--vendor-dir",
        fixture.to_str().unwrap(),
        "--source",
        "android16-6.12",
    ]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    // Five notes have one cause: the first stands for the others.
    assert!(
        text.contains(
            "android16-6.12`\n  + 4 more with the same code and message (-v lists them)\n"
        ),
        "{text}"
    );
    assert!(!text.contains("zram/tiered"), "{text}");
    let verbose = stdout(&lunar(&[
        "-v",
        "vendor",
        "check",
        "--vendor-dir",
        fixture.to_str().unwrap(),
        "--source",
        "android16-6.12",
    ]));
    assert!(
        verbose.contains("N-UNCHECKED note drivers/block/zram/tiered/config.toml 36 reference(s) to kernel symbols were not checked: no local tree of source android16-6.12"),
        "{verbose}"
    );
    assert!(!verbose.contains(" more with the same code"), "{verbose}");
    // Three of the notes are the fixture's source repository vendors, whose
    // clones are absent.
    assert!(
        text.ends_with("9 features: 0 errors, 0 warnings, 8 notes\n"),
        "{text}"
    );

    let broken = tmp("vendor-check").join("vendor");
    let _ = fs::remove_dir_all(&broken);
    copy_dir(&fixture, &broken);
    let manifest = broken.join("core/hooks/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("kind = \"original\"", "kind = \"reverse\""),
    )
    .unwrap();
    fs::write(broken.join("subsystem.toml"), "title = \"Root\"\n").unwrap();
    let dir = broken.to_str().unwrap();
    let output = lunar(&["vendor", "check", "--vendor-dir", dir, "lunar_hooks"]);
    assert_eq!(output.status.code(), Some(4));
    let text = stdout(&output);
    assert!(
        text.starts_with("E-ORIGIN error core/hooks/manifest.toml:"),
        "{text}"
    );
    assert!(!text.contains("subsystem.toml"), "{text}");

    let value = json(&lunar(&["vendor", "check", "--json", "--vendor-dir", dir]));
    assert_eq!(value["schema_version"], 1);
    let features = value["features"].as_array().unwrap();
    assert_eq!(features[0]["id"], "");
    assert_eq!(features[0]["problems"][0]["code"], "E-LAYOUT");
    assert_eq!(features[0]["problems"][0]["file"], "subsystem.toml");
    assert!(features[0]["problems"][0].get("line").is_none());
    let hooks = features.iter().find(|f| f["id"] == "core/hooks").unwrap();
    let problem = &hooks["problems"][0];
    assert_eq!(problem["code"], "E-ORIGIN");
    assert_eq!(problem["level"], "error");
    assert!(problem["line"].as_u64().is_some());

    let output = lunar(&["vendor", "check", "--vendor-dir", dir, "no_such_feature"]);
    assert_eq!(output.status.code(), Some(4));
}

/// The level words as `--color always` styles them, and as they read
/// without color.
/// lunar's own words that color styles: the level words and the status
/// words of `check --all`.
const STYLED_LEVELS: [(&str, &str); 6] = [
    ("\u{1b}[1m\u{1b}[31merror\u{1b}[0m", "error"),
    ("\u{1b}[1m\u{1b}[33mwarning\u{1b}[0m", "warning"),
    ("\u{1b}[1m\u{1b}[36mnote\u{1b}[0m", "note"),
    ("\u{1b}[1m\u{1b}[32mpass\u{1b}[0m", "pass"),
    ("\u{1b}[1m\u{1b}[31mfail\u{1b}[0m", "fail"),
    ("\u{1b}[1m\u{1b}[33mskipped\u{1b}[0m", "skipped"),
];

/// `text` without the SGR sequences that color adds.
fn without_sgr(text: &str) -> String {
    let mut parts = text.split('\u{1b}');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let end = part.find('m').unwrap_or_else(|| panic!("{text:?}"));
        assert!(part.starts_with('['), "{text:?}");
        assert!(
            part[1..end]
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b';')
        );
        out.push_str(&part[end + 1..]);
    }
    out
}

#[test]
fn color_styles_only_the_level_words_and_text_from_files_stays_escaped() {
    let broken = tmp("color").join("vendor");
    let _ = fs::remove_dir_all(&broken);
    copy_dir(&workspace().join("tests/fixtures/vendor-v2"), &broken);
    // A key written with an escaped ESC reaches the parse error's message
    // as a raw ESC; a raw ESC in a string is a parse error whose line is
    // quoted with it.
    let hooks = broken.join("core/hooks/manifest.toml");
    let text = fs::read_to_string(&hooks).unwrap();
    let key = "name = \"LunarKernel vendor hooks\"";
    assert!(text.contains(key));
    fs::write(
        &hooks,
        text.replace(key, &format!("{key}\n\"fo\\u001bo\" = 1")),
    )
    .unwrap();
    let extm = broken.join("drivers/block/zram/extm/manifest.toml");
    let text = fs::read_to_string(&extm).unwrap();
    let name = "name = \"Compressed RAM Block Device\"";
    assert!(text.contains(name));
    fs::write(
        &extm,
        text.replace(name, "name = \"Compressed \u{1b}[2JRAM\""),
    )
    .unwrap();
    let dir = broken.to_str().unwrap();
    let check_all = ["check", "--all", "--only", "vendor", "--offline"];
    for (args, prefix) in [
        (&["vendor", "check"][..], "E-PARSE "),
        (&check_all[..], "vendor E-PARSE "),
    ] {
        let run = |color: &[&str], no_color: Option<&str>| {
            let args = [color, args, &["--vendor-dir", dir][..]].concat();
            let mut command = lunar_command(&fixture_project(), &tmp("home"), &args);
            command.env_remove("NO_COLOR");
            if let Some(value) = no_color {
                command.env("NO_COLOR", value);
            }
            command.output().unwrap()
        };
        let plain = run(&["--color", "never"], None);
        assert_eq!(plain.status.code(), Some(4), "{plain:?}");
        let text = stdout(&plain);
        // --color never, auto on a pipe and auto with NO_COLOR: no ESC.
        for output in [
            &plain,
            &run(&[], None),
            &run(&["--color", "auto"], Some("1")),
        ] {
            assert!(!output.stdout.contains(&0x1b), "{output:?}");
            assert!(!output.stderr.contains(&0x1b), "{output:?}");
            assert_eq!(stdout(output), text);
        }
        assert!(
            text.contains(&format!(
                "{prefix}error core/hooks/manifest.toml:2 unknown field `fo\\u{{1b}}o`"
            )),
            "{text}"
        );
        assert!(
            text.contains("  2 | \"fo\\u001bo\" = 1\n    | ^\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "  1 | name = \"Compressed \\u{1b}[2JRAM\"\n    |                    ^\n"
            ),
            "{text}"
        );
        // The quote lines start with a space; every finding line still
        // starts with its code or section.
        assert_eq!(text.lines().filter(|l| l.starts_with(prefix)).count(), 4);
        for line in text.lines().filter(|l| l.contains(" | ")) {
            assert!(line.starts_with("  "), "{line}");
        }

        let colored = stdout(&run(&["--color", "always"], None));
        assert!(
            colored.contains(&format!("{prefix}{}", STYLED_LEVELS[0].0)),
            "{colored:?}"
        );
        // The only ESC bytes are those of lunar's own styled words.
        let unstyled = STYLED_LEVELS
            .iter()
            .fold(colored.clone(), |t, (styled, word)| t.replace(styled, word));
        assert!(!unstyled.contains('\u{1b}'), "{colored:?}");
        assert_eq!(unstyled, text);
        assert_eq!(without_sgr(&colored), text);

        let output = run(&["--color", "always", "--json"], None);
        assert!(!output.stdout.contains(&0x1b), "{output:?}");
        assert!(output.stdout.starts_with(b"{"), "{output:?}");
    }
}

/// The level of a lint, a note and an error under every source of adjustments: the command
/// line, `LUNAR_WARN`/`LUNAR_ALLOW` and `[lints]` of lunar.toml, in that order, and `CI`, which
/// keeps every lint an error.
#[test]
fn levels_follow_the_command_line_the_environment_and_lunar_toml() {
    let base = tmp("levels");
    let vendor = base.join("vendor");
    let home = base.join("home");
    let _ = fs::remove_dir_all(&base);
    copy_dir(&workspace().join("tests/fixtures/vendor-v2"), &vendor);
    // An option with a title and no description: W-DESC, a lint.
    let config = vendor.join("drivers/block/zram/extm/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let open = text.find("description = \"\"\"").unwrap();
    let body = open + "description = \"\"\"".len();
    let close = body + text[body..].find("\"\"\"\n").unwrap() + 4;
    fs::write(&config, format!("{}{}", &text[..open], &text[close..])).unwrap();
    let project = copied_project("levels-project");
    let lunar_toml = fs::read_to_string(project.join("lunar.toml")).unwrap();
    let set_lints = |lints: &str| {
        fs::write(
            project.join("lunar.toml"),
            format!("{lunar_toml}\n[lints]\n{lints}"),
        )
        .unwrap();
    };
    let dir = vendor.to_str().unwrap().to_string();
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let all = [
            &["--json", "vendor", "check", "--vendor-dir", &dir][..],
            args,
        ]
        .concat();
        let mut command = lunar_command(&project, &home, &all);
        command.envs(env.iter().copied());
        command.output().unwrap()
    };
    let w_desc = |value: &serde_json::Value| -> serde_json::Value {
        value["features"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|f| f["problems"].as_array().unwrap())
            .find(|p| p["code"] == "W-DESC")
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    };
    let notes = |value: &serde_json::Value| {
        value["features"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|f| f["problems"].as_array().unwrap())
            .filter(|p| p["code"] == "N-UNCHECKED")
            .map(|p| p["level"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    // A lint is an error by default.
    let output = run(&[], &[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(w_desc(&value)["level"], "error", "{value}");
    assert_eq!(w_desc(&value)["class"], "lint", "{value}");
    let unchecked = notes(&value).len();
    assert!(unchecked > 0, "{value}");

    // Lowered on the command line or in the environment, it is a warning; the text output
    // counts it.
    for (args, env) in [
        (&["--warn", "W-DESC"][..], &[][..]),
        (&["--warn", "lints"][..], &[][..]),
        (&[][..], &[("LUNAR_WARN", "W-DESC")][..]),
    ] {
        let output = run(args, env);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let value = json(&output);
        assert_eq!(w_desc(&value)["level"], "warning", "{value}");
        assert_eq!(w_desc(&value)["downgraded"], true, "{value}");
    }
    let mut command = lunar_command(
        &project,
        &home,
        &["vendor", "check", "--vendor-dir", &dir, "--warn", "W-DESC"],
    );
    let text = stdout(&command.output().unwrap());
    assert!(
        text.contains("1 lint(s) lowered to warnings by --warn/--allow"),
        "{text}"
    );

    // Hidden, it leaves the report and is counted; so are the notes.
    let output = run(&["--allow", "W-DESC", "--allow", "notes"], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert!(w_desc(&value).is_null(), "{value}");
    assert!(notes(&value).is_empty(), "{value}");
    assert_eq!(value["suppressed"]["W-DESC"], 1, "{value}");
    assert_eq!(value["suppressed"]["N-UNCHECKED"], unchecked, "{value}");

    // The command line wins over the environment.
    let output = run(&["--warn", "W-DESC"], &[("LUNAR_ALLOW", "W-DESC")]);
    assert_eq!(w_desc(&json(&output))["level"], "warning");

    // CI keeps every lint an error, whatever lowers it, and says so once on stderr.
    let output = run(&["--warn", "lints"], &[("CI", "true")]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(w_desc(&json(&output))["level"], "error");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("note:").count(), 1, "{stderr}");
    for value in ["", "0", "false"] {
        let output = run(&["--warn", "lints"], &[("CI", value)]);
        assert_eq!(output.status.code(), Some(0), "CI={value}: {output:?}");
    }

    // An error-class code cannot be adjusted on the command line or in the environment.
    for (args, env) in [
        (&["--warn", "E-PARSE"][..], &[][..]),
        (&["--allow", "E-PARSE"][..], &[][..]),
        (&[][..], &[("LUNAR_ALLOW", "E-PARSE")][..]),
    ] {
        let output = run(args, env);
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        assert_eq!(json(&output)["error"]["code"], "cli.usage", "{output:?}");
    }

    // [lints]: a lowered lint takes effect, except under CI; a note can be raised.
    set_lints("W-DESC = \"warn\"\n");
    let output = run(&[], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(w_desc(&json(&output))["level"], "warning");
    let output = run(&[], &[("CI", "1")]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    set_lints("W-DESC = \"warn\"\nnotes = \"deny\"\n");
    let output = run(&[], &[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(w_desc(&value)["level"], "warning", "{value}");
    assert!(
        notes(&value).iter().all(|level| level == "error"),
        "{value}"
    );
    // An error-class code in [lints] is a configuration error.
    set_lints("E-PARSE = \"allow\"\n");
    let output = run(&[], &[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(
        json(&output)["error"]["code"],
        "config.invalid",
        "{output:?}"
    );
}

#[test]
fn color_styles_the_head_and_labels_of_an_error() {
    let missing = tmp("color-error").join("missing");
    let missing = missing.to_str().unwrap();
    let run = |color: &str| {
        let args = ["--color", color, "vendor", "check", "--vendor-dir", missing];
        lunar_with_home(&fixture_project(), &tmp("home"), &args)
    };
    let plain = run("never");
    assert_eq!(plain.status.code(), Some(1), "{plain:?}");
    assert!(!plain.stderr.contains(&0x1b), "{plain:?}");
    let plain = String::from_utf8(plain.stderr).unwrap();
    assert!(
        plain.starts_with("error[vendor.directory_invalid]: "),
        "{plain}"
    );
    let colored = String::from_utf8(run("always").stderr).unwrap();
    assert!(
        colored.starts_with("\u{1b}[1m\u{1b}[31merror[vendor.directory_invalid]:\u{1b}[0m "),
        "{colored:?}"
    );
    assert!(
        colored.contains("\n\u{1b}[1m\u{1b}[32mhint:\u{1b}[0m "),
        "{colored:?}"
    );
    assert_eq!(without_sgr(&colored), plain);
}

/// A project whose [plugins] paths is tests/fixtures/plugins and a home with one fake build.
fn plugin_project(name: &str) -> (PathBuf, PathBuf) {
    let root = copied_project(&format!("{name}-project"));
    let fixtures = workspace().join("tests/fixtures/plugins");
    let lunar_toml = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        format!(
            "{lunar_toml}\n[plugins]\npaths = [\"{}\"]\n",
            fixtures.display()
        ),
    )
    .unwrap();
    let home = tmp(&format!("{name}-home"));
    let _ = fs::remove_dir_all(&home);
    let dist = home.join("dist/b1");
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("build.json"),
        r#"{"profile": "gki-android14-6.1", "source": "android14-6.1", "kernel_release": "6.1.1-x",
"version": "2026.10.1", "features": [{"name": "core/info"}, {"name": "drivers/block/zram/extm"}]}"#,
    )
    .unwrap();
    fs::write(dist.join("Image"), "image").unwrap();
    (root, home)
}

/// Runs lunar with the global flags first, so that everything after `--` reaches the plugin.
fn lunar_plugin(root: &Path, home: &Path, global: &[&str], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lunar"))
        .arg("--project")
        .arg(root)
        .arg("--home")
        .arg(home)
        .args(global)
        .args(args)
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .output()
        .unwrap()
}

fn run_dir(home: &Path, document: &serde_json::Value) -> PathBuf {
    home.join("dist/b1/plugins/fixture")
        .join(document["run"]["run_id"].as_str().unwrap())
}

#[test]
fn plugin_run_exit_codes_follow_the_result() {
    let (root, home) = plugin_project("plugin-codes");
    // mode, lunar exit code, run.json result, part of run.json error
    let table: &[(&str, i32, &str, Option<&str>)] = &[
        ("passed", 0, "valid", None),
        ("skipped", 0, "valid", None),
        ("failed", 3, "valid", None),
        ("reject", 4, "missing", None),
        ("crash", 1, "valid", Some("exited with code 1")),
        ("signal", 1, "missing", Some("killed by signal 9")),
        ("no-result", 1, "missing", Some("no result.json")),
        (
            "lie-passed",
            1,
            "valid",
            Some("exited with 0 but result.json says failed"),
        ),
        (
            "lie-failed",
            1,
            "valid",
            Some("exited with 3 but result.json says passed"),
        ),
        ("missing-artifact", 1, "invalid", Some("nope.txt")),
        ("wrong-build", 1, "invalid", Some("build_id")),
        ("broken", 1, "invalid", Some("cannot parse")),
        (
            "wrong-schema",
            1,
            "invalid",
            Some("schema_version 2 is not 1"),
        ),
        (
            "wrong-plugin",
            1,
            "invalid",
            Some("plugin \"other\" is not \"fixture\""),
        ),
        (
            "passed-with-fail",
            1,
            "invalid",
            Some("status passed with a failed check"),
        ),
        (
            "failed-without-fail",
            1,
            "invalid",
            Some("status failed without a failed check"),
        ),
        ("unsafe-artifact", 1, "invalid", Some("../")),
    ];
    for (mode, code, state, error) in table {
        let output = lunar_plugin(
            &root,
            &home,
            &["--json"],
            &["plugin", "run", "fixture", "b1", "--", mode, "b1"],
        );
        assert_eq!(output.status.code(), Some(*code), "{mode}");
        let document = json(&output);
        let run = &document["run"];
        assert_eq!(run["result"], *state, "{mode}");
        assert_eq!(run["outcome"], *code, "{mode}");
        match error {
            Some(part) => assert!(
                run["error"].as_str().unwrap().contains(part),
                "{mode}: {}",
                run["error"]
            ),
            None => assert!(run["error"].is_null(), "{mode}: {}", run["error"]),
        }
        assert_eq!(document["result"].is_null(), *state != "valid", "{mode}");
        let dir = run_dir(&home, &document);
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap();
        assert_eq!(&on_disk, run, "{mode}");
    }
    let output = lunar_plugin(
        &root,
        &home,
        &[],
        &["plugin", "run", "fixture", "b1", "--", "reject"],
    );
    assert_eq!(output.status.code(), Some(4));
    let text = stdout(&output);
    assert!(text.contains("fixture 1 on b1: REJECTED"), "{text}");
    let output = lunar_plugin(
        &root,
        &home,
        &[],
        &["plugin", "run", "fixture", "b1", "--", "failed", "b1"],
    );
    let text = stdout(&output);
    assert!(text.contains("fixture 1 on b1: failed in"), "{text}");
    assert!(
        text.contains("fixture.check  FAIL    x         y"),
        "{text}"
    );
    assert!(text.contains("fixture_seconds  1.5    s"), "{text}");
    assert!(text.contains("fixture note\nrun: "), "{text}");
}

#[test]
fn plugin_run_errors_before_the_entry_create_no_run_directory() {
    let (root, home) = plugin_project("plugin-config");
    for args in [
        &["plugin", "run", "nothing", "b1"][..],
        &["plugin", "run", "fixture", "no-such-build", "--", "passed"][..],
    ] {
        let output = lunar_plugin(&root, &home, &[], args);
        assert_eq!(output.status.code(), Some(4), "{args:?}");
    }
    assert!(!home.join("dist/b1/plugins").exists());
}

#[test]
fn plugin_context_reaches_stdin_and_names_the_same_lunar() {
    let (root, home) = plugin_project("plugin-context");
    for (global, runner) in [
        (&["--json"][..], None),
        (&["--json", "--runner", "host"][..], Some("host")),
    ] {
        let output = lunar_plugin(
            &root,
            &home,
            global,
            &["plugin", "run", "fixture", "b1", "--", "passed", "b1"],
        );
        assert_eq!(output.status.code(), Some(0));
        // stdout is exactly one JSON document; the entry's stdout went to run.log.
        let document = json(&output);
        assert_eq!(document["result"]["summary"], "fixture passed");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("fixture stderr line"), "{stderr}");
        let dir = run_dir(&home, &document);
        let log = fs::read_to_string(dir.join("run.log")).unwrap();
        assert!(log.contains("fixture stdout line") && log.contains("fixture stderr line"));
        let context = fs::read(dir.join("context.json")).unwrap();
        assert_eq!(fs::read(dir.join("stdin.json")).unwrap(), context);
        let context: serde_json::Value = serde_json::from_slice(&context).unwrap();
        assert_eq!(context["schema_version"], 1);
        assert_eq!(context["build"]["id"], "b1");
        assert_eq!(context["build"]["features"][1], "drivers/block/zram/extm");
        assert!(context["build"]["config"].is_null());
        assert_eq!(
            Path::new(context["build"]["image"].as_str().unwrap()),
            home.join("dist/b1/Image").canonicalize().unwrap()
        );
        assert_eq!(context["run"]["args"][0], "passed");
        assert_eq!(Path::new(context["run"]["dir"].as_str().unwrap()), dir);
        let prefix: Vec<&str> = context["lunar"]["argv_prefix"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(prefix[0], context["lunar"]["exe"].as_str().unwrap());
        assert_eq!(prefix[1], "--home");
        assert_eq!(Path::new(prefix[2]), home);
        assert_eq!(prefix[3], "--project");
        assert_eq!(Path::new(prefix[4]), root);
        match runner {
            Some(runner) => assert_eq!(&prefix[5..], ["--runner", runner]),
            None => assert_eq!(prefix.len(), 5, "{prefix:?}"),
        }
        assert!(context["jobs"].as_u64().unwrap() >= 1);
    }
}

#[test]
fn plugin_list_and_show() {
    let (root, home) = plugin_project("plugin-list");
    let output = lunar_plugin(&root, &home, &["--json"], &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(0));
    let list = json(&output)["plugins"].clone();
    assert_eq!(list[0]["name"], "fixture");
    assert_eq!(list[0]["entry"], "exec:run.sh");
    assert_eq!(list[0]["entry_found"], true);
    assert_eq!(
        list[0]["summary"],
        "test plugin of `lunar plugin run`: the first argument picks the outcome"
    );
    assert!(list[0].get("description").is_none());
    let output = lunar_plugin(&root, &home, &[], &["plugin", "list"]);
    let text = stdout(&output);
    assert!(text.starts_with("NAME "), "{text}");
    assert!(
        text.contains("fixture  1        yes    host (not isolated)  project"),
        "{text}"
    );
    let output = lunar_plugin(&root, &home, &[], &["plugin", "show", "fixture"]);
    let text = stdout(&output);
    assert!(text.contains("name = \"fixture\""), "{text}");
    assert!(text.contains("schema = 1"), "{text}");
    assert!(text.contains("description = "), "{text}");
    assert!(
        text.contains("entry: ") && text.contains("run.sh"),
        "{text}"
    );
    let output = lunar_plugin(&root, &home, &["--json"], &["plugin", "show", "fixture"]);
    assert_eq!(output.status.code(), Some(0));
    let show = json(&output);
    assert_eq!(show["manifest"]["schema_version"], 1);
    assert_eq!(show["manifest"]["summary"], list[0]["summary"]);
    assert!(show["manifest"].get("schema").is_none());
    assert!(show["manifest"].get("description").is_none());
    let output = lunar_plugin(&root, &home, &[], &["plugin", "show", "nothing"]);
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn plugin_run_reports_an_unrelated_broken_plugin_as_it_is() {
    let (root, home) = plugin_project("zram-broken");
    let plugins = tmp("zram-broken-plugins");
    let _ = fs::remove_dir_all(&plugins);
    let dir = plugins.join("broken");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plugin.toml"), "this is not toml [").unwrap();
    let lunar_toml = fs::read_to_string(root.join("lunar.toml")).unwrap();
    let fixtures = workspace().join("tests/fixtures/plugins");
    fs::write(
        root.join("lunar.toml"),
        lunar_toml.replace(
            &format!("paths = [\"{}\"]", fixtures.display()),
            &format!("paths = [\"{}\"]", plugins.display()),
        ),
    )
    .unwrap();
    let output = lunar_plugin(&root, &home, &[], &["plugin", "run", "zram-stress", "b1"]);
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("plugin.toml"), "{stderr}");
    assert!(!stderr.contains("[plugins] repos"), "{stderr}");
}

#[test]
fn vendor_render_prints_the_generated_files() {
    let vendor = tmp("render-vendor");
    let _ = fs::remove_dir_all(&vendor);
    let golden = workspace().join("crates/core/tests/golden/core-info");
    fs::create_dir_all(vendor.join("core/info")).unwrap();
    for file in ["manifest.toml", "config.toml", "build.toml", "README.md"] {
        fs::copy(golden.join(file), vendor.join("core/info").join(file)).unwrap();
    }
    let dir = vendor.to_str().unwrap();
    let output = lunar(&["vendor", "render", "lunar_info", "--vendor-dir", dir]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    assert!(
        text.starts_with("==> lunar/core/info/Kconfig <==\n# SPDX-License-Identifier: GPL-2.0\n"),
        "{text}"
    );
    assert!(
        text.contains("\n\n==> lunar/core/info/Kbuild <==\n"),
        "{text}"
    );
    let output = lunar(&[
        "vendor",
        "render",
        "core/info",
        "--mode",
        "module",
        "--vendor-dir",
        dir,
    ]);
    let text = stdout(&output);
    // lunar.toml sets [general] generate_modinfo.
    assert!(text.starts_with("==> core/info/Kbuild <==\n"), "{text}");
    assert!(
        text.contains(
            "\nccflags-y += <version macros>\nobj-$(CONFIG_LUNAR_CORE_INFO) += lunar_info.o\n"
        ),
        "{text}"
    );
    assert!(!text.contains("-include"), "{text}");
    assert!(
        text.ends_with("\n\n==> core/info/lunar_info.c (appended) <==\n\n/* @generated by lunar. Do not edit; run \"lunar build\" to regenerate. */\n#include <linux/module.h>\nMODULE_DESCRIPTION(\"LunarKernel version information in sysfs\");\nMODULE_AUTHOR(\"LunarKernel Developers\");\nMODULE_LICENSE(\"GPL\");\nMODULE_INFO(feature, \"core/info\");\nMODULE_INFO(origin, \"original/lunar\");\n"),
        "{text}"
    );
    let output = lunar(&["vendor", "render", "nope", "--vendor-dir", dir]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn vendor_render_shows_a_host_with_its_contributors() {
    const OEM: &str = "oems/acme/kernel/sched/demo";
    let fixture = workspace().join("tests/fixtures/vendor-v2");
    let dir = fixture.to_str().unwrap();
    let render = |args: &[&str]| {
        let mut all = vec!["vendor", "render"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--vendor-dir", dir]);
        lunar(&all)
    };
    let plain = stdout(&render(&["kernel/sched/demo"]));
    assert!(!plain.contains("contrib/"), "{plain}");
    let output = render(&["kernel/sched/demo", "--with", OEM]);
    assert_eq!(output.status.code(), Some(0));
    let text = stdout(&output);
    let line = format!(
        "sched_demo-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_KERNEL_SCHED_DEMO)) += contrib/{OEM}/demo_oem.o\n"
    );
    assert!(
        text.contains(&format!(
            "sched_demo-y := core.o util.o\n# contribution of {OEM}\n{line}"
        )),
        "{text}"
    );
    let kconfig = format!("\n==> lunar/kernel/sched/demo/contrib/{OEM}/Kconfig <==\n");
    assert!(text.contains(&kconfig), "{text}");
    assert!(
        text.contains("\tselect LUNAR_KERNEL_SCHED_DEMO_OEM_HOOKS\n"),
        "{text}"
    );

    let text = stdout(&render(&[
        "kernel/sched/demo",
        "--mode",
        "module",
        "--with",
        OEM,
    ]));
    assert!(
        text.contains(&line) && !text.contains("Kconfig <=="),
        "{text}"
    );

    // The contributor alone: its Kconfig, below the host; no module form.
    let text = stdout(&render(&[OEM]));
    assert!(text.starts_with(&kconfig[1..]), "{text}");
    assert_eq!(text.matches("==> ").count(), 1, "{text}");
    let output = render(&[OEM, "--mode", "module"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--mode module --with"),
        "{output:?}"
    );
    // --with names a feature that does not contribute to the host.
    let output = render(&["kernel/sched/demo", "--with", "core/info"]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn vendor_render_names_a_rust_object_by_the_module_macro_the_scan_reads() {
    if !bwrap_or_skip("vendor_render_names_a_rust_object_by_the_module_macro_the_scan_reads") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("render-rust");
    scan_runtime(&vendor);
    write_feature(
        &vendor,
        "core/r",
        &[
            (
                "manifest.toml",
                &explain_manifest("Demo Rust module", "kind = \"original\"", ""),
            ),
            ("config.toml", "[enable]\n"),
            ("README.md", "# Fixture\n\nA Rust module.\n"),
            (
                "main.rs",
                "lunar::module! {\n    type: Demo,\n    name: \"lunar_named\",\n}\n",
            ),
        ],
    );
    // The plugin's facts of the sources, recorded or asked for.
    support::index(&vendor);
    let dir = vendor.to_str().unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &["vendor", "render", "core/r", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(text.contains("+= lunar_named.o\n"), "{text}");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
}

/// A vendor tree with a root vendor `lunar` and the member `lunar-x` at
/// `oems/x`, which serves android14-6.1 only, and profiles that select
/// `core/a` or `oems/x/b` on android16-6.12.
fn two_vendor_case(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = copied_project(&format!("{name}-project"));
    let vendor = tmp(&format!("{name}-vendor"));
    let home = tmp(&format!("{name}-home"));
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    let vendor_toml = |id: &str, namespace: &str, branches: &str, extra: &str| {
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = {branches}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}"
        )
    };
    fs::create_dir_all(vendor.join("oems/x")).unwrap();
    fs::write(
        vendor.join("vendor.toml"),
        vendor_toml("lunar", "", "[\"*\"]", "members = [\"oems/x\"]\n"),
    )
    .unwrap();
    fs::write(
        vendor.join("oems/x/vendor.toml"),
        vendor_toml(
            "lunar-x",
            "oems/x",
            "[\"android14-6.1\"]",
            "requires = [\"lunar\"]\n",
        ),
    )
    .unwrap();
    for (id, branches) in [("core/a", "\"*\""), ("oems/x/b", "\"android14-6.1\"")] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [{branches}]\n[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(
            dir.join("README.md"),
            format!("# {id}\n\nFixture option for {id}.\n"),
        )
        .unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    for (profile, feature) in [("two-a", "core/a"), ("two-b", "oems/x/b")] {
        fs::write(
            root.join(format!("profiles/{profile}.toml")),
            format!("name = \"{profile}\"\nsource = \"android16-6.12\"\nfeatures = [{{ name = \"{feature}\", mode = \"builtin\" }}]\n"),
        )
        .unwrap();
    }
    (root, vendor, home)
}

#[test]
fn build_plan_lists_vendors_features_and_steps() {
    let (root, vendor, home) = two_vendor_case("plan");
    let dir = vendor.to_str().unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &["build", "two-a", "--plan", "--json", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["schema_version"], 1);
    let vendors: Vec<_> = value["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| (v["id"].clone(), v["features"].clone()))
        .collect();
    // Only the vendors of the build's features and the vendors they require.
    assert_eq!(
        vendors,
        [(serde_json::json!("lunar"), serde_json::json!(1))]
    );
    assert!(value["vendors"][0].get("member_of").is_none());
    assert_eq!(value["features"][0]["id"], "core/a");
    assert_eq!(value["features"][0]["vendor"], "lunar");
    let steps: Vec<&str> = value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step"].as_str().unwrap())
        .collect();
    assert_eq!(steps.first(), Some(&"resolve"));
    assert!(steps.contains(&"compile"), "{steps:?}");

    let until = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "two-a",
            "--plan",
            "--json",
            "--until",
            "configure",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(until.status.code(), Some(0), "{until:?}");
    let last = json(&until)["steps"].as_array().unwrap().last().unwrap()["step"].clone();
    assert_eq!(last, "configure");

    // The member does not serve android16-6.12.
    let output = lunar_with_home(
        &root,
        &home,
        &["build", "two-b", "--plan", "--json", "--vendor-dir", dir],
    );
    let error = error_document(&output, "vendor.branch_unsupported", 4);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lunar-x"),
        "{error}"
    );
}

#[test]
fn build_plan_release_channels() {
    let (root, vendor, home) = two_vendor_case("plan-channel");
    let dir = vendor.to_str().unwrap();
    let plan = |extra: &[&str]| {
        let mut args = vec!["build", "two-a", "--plan", "--json", "--vendor-dir", dir];
        args.extend_from_slice(extra);
        lunar_with_home(&root, &home, &args)
    };
    // Without --channel: nightly.
    let output = plan(&[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["channel"]["name"], "nightly");
    assert_eq!(value["channel"]["external"], false);
    let uname = value["channel"]["uname"].as_str().unwrap();
    assert!(uname.starts_with("lunar-nightly-"), "{uname}");
    assert_eq!(
        value["uname_suffix"].as_str().unwrap(),
        format!("-android16-6-{uname}")
    );
    // nova is external; every vendor of this tree is private.
    let error = error_document(&plan(&["--channel", "nova"]), "release.private_features", 4);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("core/a (vendor lunar)"),
        "{error}"
    );
    let output = plan(&["--channel", "nightly"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    error_document(
        &plan(&["--channel", "weekly"]),
        "release.unknown_channel",
        4,
    );
    // --version keeps the uname of product versions and has no channel; a
    // release version is published, so it passes the same gate.
    let output = plan(&["--version", "nightly.20261023"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert!(value["channel"].is_null());
    let suffix = value["uname_suffix"].as_str().unwrap();
    assert!(
        suffix.starts_with("-android16-6-lunar-nightly.20261023-g"),
        "{suffix}"
    );
    let error = error_document(
        &plan(&["--version", "2026.10.1"]),
        "release.private_features",
        4,
    );
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("version 2026.10.1"),
        "{error}"
    );
    let output = plan(&["--version", "2026.10.1", "--channel", "nova"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
}

#[test]
fn build_plan_day_number() {
    let (root, vendor, home) = two_vendor_case("plan-day-number");
    let dir = vendor.to_str().unwrap();
    // No features, so nothing private for the external channel to refuse.
    fs::write(
        root.join("profiles/bare.toml"),
        "name = \"bare\"\nsource = \"android16-6.12\"\n",
    )
    .unwrap();
    let plan = |profile: &str, extra: &[&str]| {
        let mut args = vec!["build", profile, "--plan", "--json", "--vendor-dir", dir];
        args.extend_from_slice(extra);
        lunar_with_home(&root, &home, &args)
    };
    // {n} as given: the release tags are not read.
    let output = plan("bare", &["--channel", "nova", "--day-number", "3"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    let uname = value["channel"]["uname"].as_str().unwrap();
    assert!(uname.starts_with("lunar-nova-"), "{uname}");
    assert!(uname.contains(".3-g"), "{uname}");
    // nightly has no {n}.
    let error = error_document(
        &plan("two-a", &["--day-number", "3"]),
        "release.day_number_unused",
        4,
    );
    assert_eq!(
        error["error"]["next"],
        serde_json::json!(["lunar build two-a --plan --channel nightly"])
    );
    // From 1, and not with --version.
    error_document(
        &plan("bare", &["--channel", "nova", "--day-number", "0"]),
        "cli.usage",
        4,
    );
    error_document(
        &plan("bare", &["--version", "2026.10.1", "--day-number", "2"]),
        "cli.usage",
        4,
    );
}

#[test]
fn build_checks_release_before_vendor_index() {
    let (root, vendor, home) = two_vendor_case("build-release-order");
    fs::remove_file(vendor.join("oems/x/vendor.toml")).unwrap();
    let build = |extra: &[&str]| {
        let mut args = vec![
            "build",
            "aurora-android17-6.18",
            "--json",
            "--runner",
            "host",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        lunar_with_home(&root, &home, &args)
    };
    error_document(&build(&[]), "vendor.manifest_invalid", 4);
    error_document(
        &build(&["--day-number", "3"]),
        "release.day_number_unused",
        4,
    );
    error_document(
        &build(&["--channel", "weekly"]),
        "release.unknown_channel",
        4,
    );
}

#[test]
fn explain_reports_the_vendor_and_the_profile() {
    let (root, vendor, home) = two_vendor_case("explain");
    let dir = vendor.to_str().unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &["explain", "oems/x/b", "--json", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["kind"], "feature");
    assert!(value["definition"].get("format").is_none());
    assert_eq!(value["definition"]["vendor"]["id"], "lunar-x");
    assert_eq!(value["definition"]["vendor"]["visibility"], "private");
    assert_eq!(value["definition"]["vendor"]["visibility_source"], "vendor");
    assert_eq!(value["definition"]["origin"]["kind"], "original");
    assert!(value["definition"]["origin"].get("reference").is_none());
    assert!(value["in_profile"].is_null());

    let manifest = vendor.join("core/a/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    let text = text.replacen(
        "kind = \"original\"",
        "kind = \"original\"\nreference = [\"one port\", \"another port\"]",
        1,
    );
    fs::write(&manifest, text).unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &["explain", "core/a", "--json", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        json(&output)["definition"]["origin"]["reference"],
        serde_json::json!(["one port", "another port"])
    );
    let human = lunar_with_home(&root, &home, &["explain", "core/a", "--vendor-dir", dir]);
    let references: Vec<String> = stdout(&human)
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("reference:"))
        .map(|value| value.trim().to_string())
        .collect();
    assert_eq!(references, ["one port", "another port"], "{human:?}");

    let output = lunar_with_home(
        &root,
        &home,
        &[
            "explain",
            "CONFIG_LUNAR_CORE_A",
            "--profile",
            "two-a",
            "--json",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["kind"], "symbol");
    assert_eq!(value["definition"]["defined_by"][0]["feature"], "core/a");
    assert_eq!(value["in_profile"]["profile"], "two-a");

    let human = lunar_with_home(&root, &home, &["explain", "core/a", "--vendor-dir", dir]);
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    assert!(
        stdout(&human).starts_with(
            "feature core/a\n  vendor:     lunar\n  visibility: private (from the vendor)\n"
        ),
        "{human:?}"
    );

    let output = lunar_with_home(
        &root,
        &home,
        &["explain", "no_such_thing", "--json", "--vendor-dir", dir],
    );
    error_document(&output, "explain.unknown_subject", 4);
}

#[test]
fn explain_shows_the_derived_values_by_module() {
    let (root, vendor, home) = two_vendor_case("explain-derived");
    let dir = vendor.to_str().unwrap();
    // core/a: two C module directories, an export golden and a parameter
    // that the sources declare.
    let feature = vendor.join("core/a");
    for (module, body) in [
        (
            "m1",
            "static int level = 0x10;\nmodule_param(level, int, 0644);\nMODULE_PARM_DESC(level, \"Level.\");\nint f_one(void) { return 1; }\nEXPORT_SYMBOL_GPL(f_one);\n",
        ),
        (
            "m2",
            "int f_two(void) { return 2; }\nEXPORT_SYMBOL(f_two);\n",
        ),
    ] {
        fs::create_dir_all(feature.join(module)).unwrap();
        fs::write(feature.join(format!("{module}/{module}.c")), body).unwrap();
    }
    fs::create_dir_all(feature.join("abi")).unwrap();
    fs::write(
        feature.join("abi/expected-exports.symvers"),
        "0x00000001\tf_one\t-\tEXPORT_SYMBOL_GPL\t\n0x00000002\tf_two\t-\tEXPORT_SYMBOL\t\n",
    )
    .unwrap();
    fs::remove_file(feature.join("build.toml")).unwrap();

    let output = lunar_with_home(
        &root,
        &home,
        &["explain", "core/a", "--json", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    let derived = &value["definition"]["derived"];
    let modules = derived["modules"].as_array().unwrap();
    assert_eq!(modules.len(), 2, "{derived}");
    assert_eq!(modules[0]["name"], "m1");
    assert_eq!(modules[0]["dir"], "m1");
    assert_eq!(modules[0]["entry"], "m1/m1.c");
    assert_eq!(modules[0]["exports"][0]["name"], "f_one");
    assert_eq!(modules[0]["exports"][0]["gpl"], true);
    assert_eq!(modules[0]["params"][0], "level");
    assert_eq!(modules[1]["exports"][0]["name"], "f_two");
    assert_eq!(modules[1]["exports"][0]["gpl"], false);
    let field = |key: &str| {
        derived["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["key"] == key)
            .cloned()
            .unwrap_or_else(|| panic!("no {key} in {derived}"))
    };
    assert_eq!(field("enable.type")["value"], "bool");
    assert_eq!(field("enable.type")["origin"], "derived");
    assert_eq!(field("enable.title")["origin"], "default");
    assert_eq!(field("enable.symbol")["value"], "LUNAR_CORE_A");
    assert_eq!(field("enable.symbol")["origin"], "derived");
    assert!(field("enable.symbol")["derived"].is_null());
    assert_eq!(field("params.level")["value"], "source declaration");
    assert_eq!(field("params.level.type")["value"], "int");
    assert_eq!(field("params.level.perm")["value"], "0o644");
    assert_eq!(field("params.level.object")["value"], "m1");
    assert_eq!(field("params.level.type")["from"]["file"], "core/a/m1/m1.c");
    assert_eq!(field("params.level.type")["from"]["line"], 2);
    for (key, value, rule) in [
        ("params.level.default", "16", "source initializer"),
        (
            "params.level.description",
            "Level.",
            "source parameter description",
        ),
        (
            "enable.description",
            "Fixture option for core/a.\n\nIf unsure, say N.",
            "first paragraph of README.md",
        ),
    ] {
        let field = field(key);
        assert_eq!(field["value"], value, "{key}");
        assert_eq!(field["origin"], "derived", "{key}");
        assert_eq!(field["from"]["rule"], rule, "{key}");
    }
    assert_eq!(field("object")["from"]["rule"], "feature directory");
    // The text shows the same values by module; the derived object list is
    // the modules, not a value line.
    let human = lunar_with_home(&root, &home, &["explain", "core/a", "--vendor-dir", dir]);
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    let text = stdout(&human);
    for line in [
        "  derived\n",
        "bool \u{2190} support.modes of manifest.toml\n",
        "LUNAR_CORE_A \u{2190} vendor id and feature ID\n",
        "\"Fixture option for core/a.\\n\\nIf unsure, say N.\" \u{2190} first paragraph of README.md\n",
        "16 \u{2190} source initializer\n",
        "Level. \u{2190} source parameter description\n",
        "  module m1 \u{2190} m1/, entry m1/m1.c\n",
        "    exports: 1 (GPL 1) \u{2190} abi/expected-exports.symvers\n",
        "      level  int   0o644       \u{2190} core/a/m1/m1.c:2\n",
        "  module m2 \u{2190} m2/, entry m2/m2.c\n",
        "    exports: 1 (GPL 0) \u{2190} abi/expected-exports.symvers\n",
    ] {
        assert!(text.contains(line), "missing {line:?} in\n{text}");
    }
    assert!(!text.contains("    object "), "{text}");
}

/// Writes the files of feature `id` of the vendor tree `vendor`: `(path,
/// text)` relative to the feature.
fn write_feature(vendor: &Path, id: &str, files: &[(&str, &str)]) {
    let dir = vendor.join(id);
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// The manifest of an explain fixture: `name`, its origin, both modes and
/// `extra` (relations and parameters).
fn explain_manifest(name: &str, origin: &str, extra: &str) -> String {
    format!(
        "name = \"{name}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\n{origin}\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n{extra}"
    )
}

/// `lunar explain <id>` as text and as JSON (its `definition.derived`).
fn explain_derived(
    root: &Path,
    home: &Path,
    vendor: &Path,
    id: &str,
) -> (String, serde_json::Value) {
    // The plugin's facts of the sources, recorded or asked for.
    support::index(vendor);
    let dir = vendor.to_str().unwrap();
    let human = lunar_with_home(root, home, &["explain", id, "--vendor-dir", dir]);
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    let output = lunar_with_home(root, home, &["explain", id, "--json", "--vendor-dir", dir]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    (stdout(&human), value["definition"]["derived"].clone())
}

#[test]
fn explain_shows_implicit_params_and_plain_descriptions() {
    let (root, vendor, home) = two_vendor_case("explain-implicit-param");
    write_feature(
        &vendor,
        "core/demo",
        &[
            (
                "manifest.toml",
                &explain_manifest("Demo", "kind = \"original\"", ""),
            ),
            ("config.toml", "[enable]\n"),
            ("README.md", "# Demo\n\nA demo feature.\n"),
            (
                "demo.c",
                "// SPDX-License-Identifier: GPL-2.0\nstatic bool flag = true;\nmodule_param(flag, bool, 0644);\nMODULE_PARM_DESC(flag, \"Enable the \\\"fast\\\" path.\");\n",
            ),
        ],
    );
    let (text, derived) = explain_derived(&root, &home, &vendor, "core/demo");
    assert_eq!(derived["modules"][0]["params"], serde_json::json!(["flag"]));
    let fields = derived["fields"].as_array().unwrap();
    assert!(
        fields.contains(&serde_json::json!({
            "key": "params.flag",
            "value": "source declaration",
            "origin": "derived",
            "from": { "file": "core/demo/demo.c", "line": 3 },
        })),
        "{derived:#}"
    );
    let description = r#"Enable the "fast" path."#;
    let field = fields
        .iter()
        .find(|f| f["key"] == "params.flag.description")
        .unwrap();
    assert_eq!(field["value"], description);
    assert!(
        text.lines().any(|line| {
            line.trim_start().starts_with("params.flag:") && line.contains("core/demo/demo.c:3")
        }),
        "{text}"
    );
    assert!(
        text.lines().any(|line| {
            line.trim_start().starts_with("params.flag.description:") && line.contains(description)
        }),
        "{text}"
    );
}

/// Several Rust module directories with written objects (glue), an export
/// golden attributed by module, and parameters their sources declare.
#[test]
fn explain_golden_multi_module_rust_with_goldened_exports() {
    if !bwrap_or_skip("explain_golden_multi_module_rust_with_goldened_exports") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("explain-golden-millet");
    scan_runtime(&vendor);
    write_feature(
        &vendor,
        "power/millet",
        &[
            (
                "manifest.toml",
                &explain_manifest(
                    "Demo millet (Rust)",
                    "kind = \"reverse\"\nvendor = \"xiaomi\"",
                    "[stock]\nreplaces = [\"millet_core\", \"millet_sig\"]\n[params]\nmillet_debug = { description = \"Debug level.\" }\nfrozen_uid_min = { description = \"Lowest UID recorded.\" }\n",
                ),
            ),
            ("config.toml", "[enable]\n"),
            ("README.md", "# Fixture\n\nDemo millet.\n"),
            (
                "millet_core/main.rs",
                "// SPDX-License-Identifier: GPL-2.0\nlunar::params! {\n    DEBUG: u32 { name: millet_debug, symbol: true },\n    UID_MIN: i32 { default: 10000, name: frozen_uid_min, perm: group_rw, symbol: true },\n}\n#[lunar::export(c_header)]\nfn register_millet_hook(kind: i32) -> i32 { 0 }\n#[lunar::export(c_header)]\nfn millet_sendto_user(uid: i32) -> i32 { 0 }\n",
            ),
            (
                "millet_sig/main.rs",
                "// SPDX-License-Identifier: GPL-2.0\n#[lunar::export(c_header)]\nfn millet_sig_state() -> i32 { 0 }\n#[lunar::c_fn(android_vh_do_send_sig_info)]\nfn sig_hook(_unused: *mut c_void, _sig: i32) {}\n",
            ),
            ("ffi/mod.rs", "// SPDX-License-Identifier: GPL-2.0\n"),
            (
                "ffi/millet.h",
                "/* SPDX-License-Identifier: GPL-2.0 */\nextern unsigned int millet_debug;\nint register_millet_hook(int type);\nint millet_sendto_user(int uid);\nint millet_sig_state(void);\nvoid android_vh_do_send_sig_info(void *unused, int sig);\nvoid sig_hook(void *unused, int sig);\n",
            ),
            (
                "build.toml",
                "object = [\n  {\n    name = \"millet_core\",\n    glue = true,\n    sources = [\"millet_core/main.rs\"],\n    when = \"enable\",\n  },\n  {\n    name = \"millet_sig\",\n    glue = true,\n    sources = [\"millet_sig/main.rs\"],\n    when = \"enable\",\n  },\n]\n",
            ),
            (
                "abi/expected-exports.symvers",
                "0x00000001\tregister_millet_hook\t-\tEXPORT_SYMBOL_GPL\t\n0x00000002\tmillet_sendto_user\t-\tEXPORT_SYMBOL_GPL\t\n0x00000003\tmillet_sig_state\t-\tEXPORT_SYMBOL_GPL\t\n",
            ),
        ],
    );
    let (text, derived) = explain_derived(&root, &home, &vendor, "power/millet");
    let expected_text = concat!(
        "feature power/millet\n",
        "  vendor:     lunar\n",
        "  visibility: private (from the vendor)\n",
        "  origin:     reverse from xiaomi\n",
        "  branches:   *\n",
        "  modes:      builtin, module\n",
        "  requires:   rust/lunar\n",
        "  replaces:   millet_core, millet_sig\n",
        "  derived\n",
        "    relations.requires:            rust/lunar ← Rust sources of the feature\n",
        "    enable.type:                   tristate ← support.modes of manifest.toml\n",
        "    enable.title:                  Demo millet (Rust) ← manifest.toml (default)\n",
        "    enable.symbol:                 LUNAR_POWER_MILLET ← vendor id and feature ID\n",
        "    enable.description:            \"Demo millet.\\n\\nIf unsure, say N.\" ← first paragraph of README.md\n",
        "    params.frozen_uid_min.default: 10000 ← source initializer\n",
        "    params.millet_debug.default:   0 ← source initializer\n",
        "    license.spdx:                  GPL-2.0-only ← ffi/millet.h:1\n",
        "  module millet_core ← millet_core/, entry millet_core/main.rs\n",
        "    exports: 2 (GPL 2) ← abi/expected-exports.symvers\n",
        "    glue:    data 1, export 2 ← Rust sources and headers of the feature\n",
        "    params\n",
        "      NAME            TYPE  PERMISSION  FROM\n",
        "      frozen_uid_min  int   0o660       ← power/millet/millet_core/main.rs:4\n",
        "      millet_debug    uint  0o644       ← power/millet/millet_core/main.rs:3\n",
        "  module millet_sig ← millet_sig/, entry millet_sig/main.rs\n",
        "    exports: 1 (GPL 1) ← abi/expected-exports.symvers\n",
        "    glue:    callback 1, export 1 ← Rust sources and headers of the feature\n",
    );
    assert_eq!(text, expected_text);
    let expected: serde_json::Value = serde_json::from_str(
        r#"{
  "modules": [
    {
      "name": "millet_core",
      "dir": "millet_core",
      "entry": "millet_core/main.rs",
      "exports": [
        {
          "name": "register_millet_hook",
          "gpl": true
        },
        {
          "name": "millet_sendto_user",
          "gpl": true
        }
      ],
      "params": [
        "frozen_uid_min",
        "millet_debug"
      ],
      "glue": {
        "data": 1,
        "export": 2
      }
    },
    {
      "name": "millet_sig",
      "dir": "millet_sig",
      "entry": "millet_sig/main.rs",
      "exports": [
        {
          "name": "millet_sig_state",
          "gpl": true
        }
      ],
      "params": [],
      "glue": {
        "callback": 1,
        "export": 1
      }
    }
  ],
  "fields": [
    {
      "key": "relations.requires",
      "value": "rust/lunar",
      "origin": "derived",
      "from": {
        "rule": "Rust sources of the feature"
      }
    },
    {
      "key": "enable.type",
      "value": "tristate",
      "origin": "derived",
      "from": {
        "rule": "support.modes of manifest.toml"
      }
    },
    {
      "key": "enable.title",
      "value": "Demo millet (Rust)",
      "origin": "default",
      "from": {
        "file": "manifest.toml"
      }
    },
    {
      "key": "enable.symbol",
      "value": "LUNAR_POWER_MILLET",
      "origin": "derived",
      "from": {
        "rule": "vendor id and feature ID"
      }
    },
    {
      "key": "enable.description",
      "value": "Demo millet.\n\nIf unsure, say N.",
      "origin": "derived",
      "from": {
        "rule": "first paragraph of README.md"
      }
    },
    {
      "key": "params.frozen_uid_min.object",
      "value": "millet_core",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.frozen_uid_min.type",
      "value": "int",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.frozen_uid_min.perm",
      "value": "0o660",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.frozen_uid_min.default",
      "value": "10000",
      "origin": "derived",
      "from": {
        "rule": "source initializer"
      }
    },
    {
      "key": "params.millet_debug.object",
      "value": "millet_core",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.millet_debug.type",
      "value": "uint",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.millet_debug.perm",
      "value": "0o644",
      "origin": "derived",
      "from": {
        "file": "power/millet/millet_core/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.millet_debug.default",
      "value": "0",
      "origin": "derived",
      "from": {
        "rule": "source initializer"
      }
    },
    {
      "key": "license.spdx",
      "value": "GPL-2.0-only",
      "origin": "derived",
      "from": {
        "file": "ffi/millet.h",
        "line": 1
      }
    }
  ]
}"#,
    )
    .unwrap();
    assert_eq!(derived, expected, "{derived:#}");
}

/// One glue object whose Rust root is main.rs and whose first link inputs
/// are C files: the entry is main.rs.
#[test]
fn explain_golden_rust_root_with_c_link_inputs() {
    if !bwrap_or_skip("explain_golden_rust_root_with_c_link_inputs") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("explain-golden-walt");
    scan_runtime(&vendor);
    write_feature(
        &vendor,
        "sched/walt",
        &[
            (
                "manifest.toml",
                &explain_manifest(
                    "Demo WALT",
                    "kind = \"import\"\nvendor = \"qcom\"",
                    "[relations]\noptional = [\"core/a\"]\n[stock]\nreplaces = [\"sched_walt\"]\n[params]\nmidpoint_freq = { default = 1900000, description = \"Midpoint frequency in kHz.\", perm = 0o400, type = \"int\" }\n",
                ),
            ),
            ("config.toml", "[enable]\ndescription = \"Demo WALT.\"\n"),
            (
                "walt.c",
                "// SPDX-License-Identifier: GPL-2.0\nint walt_init(void) { return 0; }\n",
            ),
            (
                "boost.c",
                "// SPDX-License-Identifier: GPL-2.0\nint walt_boost(void) { return 0; }\n",
            ),
            (
                "main.rs",
                "// SPDX-License-Identifier: GPL-2.0\nlunar::params! { MIDPOINT_FREQ: i32 { default: 1900000, perm: root_read, prefix: sched_walt }, }\n#[lunar::export(c_header)]\nfn core_ctl_set_boost(boost: bool) -> i32 { 0 }\n",
            ),
            (
                "walt.h",
                "/* SPDX-License-Identifier: GPL-2.0 */\nint core_ctl_set_boost(bool boost);\n",
            ),
            (
                "build.toml",
                "object = [\n  # Link order.\n  {\n    name = \"sched_walt\",\n    glue = true,\n    sources = [\"walt.c\", \"boost.c\", \"main.rs\"],\n    when = \"enable\",\n  },\n]\n",
            ),
            (
                "abi/expected-exports.symvers",
                "0x00000001\tcore_ctl_set_boost\t-\tEXPORT_SYMBOL_GPL\t\n",
            ),
        ],
    );
    let (text, derived) = explain_derived(&root, &home, &vendor, "sched/walt");
    let expected_text = concat!(
        "feature sched/walt\n",
        "  vendor:     lunar\n",
        "  visibility: private (from the vendor)\n",
        "  origin:     import from qcom\n",
        "  branches:   *\n",
        "  modes:      builtin, module\n",
        "  requires:   rust/lunar\n",
        "  optional:   core/a\n",
        "  replaces:   sched_walt\n",
        "  layers\n",
        "    FILE                                                  TEXT\n",
        "    boards/device/aurora/device.toml:169                  \"sched/walt\" = {\n",
        "    profiles/gki-android17-6.18-aurora-debugext.toml:116  name = \"sched/walt\",\n",
        "    profiles/gki-android17-6.18-aurora-walt.toml:102      name = \"sched/walt\",\n",
        "  derived\n",
        "    relations.requires: rust/lunar ← Rust sources of the feature\n",
        "    enable.type:        tristate ← support.modes of manifest.toml\n",
        "    enable.title:       Demo WALT ← manifest.toml (default)\n",
        "    enable.symbol:      LUNAR_SCHED_WALT ← vendor id and feature ID\n",
        "    license.spdx:       GPL-2.0-only ← boost.c:1\n",
        "  module sched_walt ← feature root, entry main.rs\n",
        "    exports: 1 (GPL 1) ← abi/expected-exports.symvers\n",
        "    glue:    export 1 ← Rust sources and headers of the feature\n",
        "    params\n",
        "      NAME           TYPE                                   PERMISSION  FROM\n",
        "      midpoint_freq  not derived, written in manifest.toml\n",
    );
    assert_eq!(text, expected_text);
    let expected: serde_json::Value = serde_json::from_str(
        r#"{
  "modules": [
    {
      "name": "sched_walt",
      "dir": "",
      "entry": "main.rs",
      "exports": [
        {
          "name": "core_ctl_set_boost",
          "gpl": true
        }
      ],
      "params": [
        "midpoint_freq"
      ],
      "glue": {
        "export": 1
      }
    }
  ],
  "fields": [
    {
      "key": "relations.requires",
      "value": "rust/lunar",
      "origin": "derived",
      "from": {
        "rule": "Rust sources of the feature"
      }
    },
    {
      "key": "enable.type",
      "value": "tristate",
      "origin": "derived",
      "from": {
        "rule": "support.modes of manifest.toml"
      }
    },
    {
      "key": "enable.title",
      "value": "Demo WALT",
      "origin": "default",
      "from": {
        "file": "manifest.toml"
      }
    },
    {
      "key": "enable.symbol",
      "value": "LUNAR_SCHED_WALT",
      "origin": "derived",
      "from": {
        "rule": "vendor id and feature ID"
      }
    },
    {
      "key": "params.midpoint_freq.object",
      "value": "sched_walt",
      "origin": "derived",
      "from": {
        "rule": "only object of build.toml"
      }
    },
    {
      "key": "license.spdx",
      "value": "GPL-2.0-only",
      "origin": "derived",
      "from": {
        "file": "boost.c",
        "line": 1
      }
    }
  ]
}"#,
    )
    .unwrap();
    assert_eq!(derived, expected, "{derived:#}");
}

/// One Rust root without build.toml whose parameters take their type,
/// permission and object from the declarations in main.rs.
#[test]
fn explain_golden_module_parameters_of_a_rust_root() {
    if !bwrap_or_skip("explain_golden_module_parameters_of_a_rust_root") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("explain-golden-kshrink");
    scan_runtime(&vendor);
    write_feature(
        &vendor,
        "mm/kshrink_slabd",
        &[
            (
                "manifest.toml",
                &explain_manifest(
                    "Demo slab shrinking (Rust)",
                    "kind = \"reverse\"\nvendor = \"xiaomi\"",
                    "[stock]\nreplaces = [\"kshrink_slabd\"]\n[params]\ninterval = { description = \"Quiet interval in jiffies.\" }\nverbose = { description = \"Log each shrink.\" }\n",
                ),
            ),
            ("config.toml", "[enable]\n"),
            ("README.md", "# Fixture\n\nDemo slab shrinking.\n"),
            (
                "main.rs",
                "// SPDX-License-Identifier: GPL-2.0\nlunar::params! {\n    INTERVAL: u32 { default: 249, symbol: true },\n    VERBOSE: bool { symbol: true },\n}\n",
            ),
        ],
    );
    let (text, derived) = explain_derived(&root, &home, &vendor, "mm/kshrink_slabd");
    let expected_text = concat!(
        "feature mm/kshrink_slabd\n",
        "  vendor:     lunar\n",
        "  visibility: private (from the vendor)\n",
        "  origin:     reverse from xiaomi\n",
        "  branches:   *\n",
        "  modes:      builtin, module\n",
        "  requires:   rust/lunar\n",
        "  replaces:   kshrink_slabd\n",
        "  derived\n",
        "    relations.requires:      rust/lunar ← Rust sources of the feature\n",
        "    enable.type:             tristate ← support.modes of manifest.toml\n",
        "    enable.title:            Demo slab shrinking (Rust) ← manifest.toml (default)\n",
        "    enable.symbol:           LUNAR_MM_KSHRINK_SLABD ← vendor id and feature ID\n",
        "    enable.description:      \"Demo slab shrinking.\\n\\nIf unsure, say N.\" ← first paragraph of README.md\n",
        "    params.interval.default: 249 ← source initializer\n",
        "    params.verbose.default:  false ← source initializer\n",
        "    license.spdx:            GPL-2.0-only ← main.rs:1\n",
        "  module kshrink_slabd ← feature root, entry main.rs\n",
        "    params\n",
        "      NAME      TYPE  PERMISSION  FROM\n",
        "      interval  uint  0o644       ← mm/kshrink_slabd/main.rs:3\n",
        "      verbose   bool  0o644       ← mm/kshrink_slabd/main.rs:4\n",
    );
    assert_eq!(text, expected_text);
    let expected: serde_json::Value = serde_json::from_str(
        r#"{
  "modules": [
    {
      "name": "kshrink_slabd",
      "dir": "",
      "entry": "main.rs",
      "exports": [],
      "params": [
        "interval",
        "verbose"
      ],
      "glue": {}
    }
  ],
  "fields": [
    {
      "key": "relations.requires",
      "value": "rust/lunar",
      "origin": "derived",
      "from": {
        "rule": "Rust sources of the feature"
      }
    },
    {
      "key": "enable.type",
      "value": "tristate",
      "origin": "derived",
      "from": {
        "rule": "support.modes of manifest.toml"
      }
    },
    {
      "key": "enable.title",
      "value": "Demo slab shrinking (Rust)",
      "origin": "default",
      "from": {
        "file": "manifest.toml"
      }
    },
    {
      "key": "enable.symbol",
      "value": "LUNAR_MM_KSHRINK_SLABD",
      "origin": "derived",
      "from": {
        "rule": "vendor id and feature ID"
      }
    },
    {
      "key": "enable.description",
      "value": "Demo slab shrinking.\n\nIf unsure, say N.",
      "origin": "derived",
      "from": {
        "rule": "first paragraph of README.md"
      }
    },
    {
      "key": "object",
      "value": "kshrink_slabd (main.rs)",
      "origin": "derived",
      "from": {
        "rule": "feature directory"
      }
    },
    {
      "key": "params.interval.object",
      "value": "kshrink_slabd",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.interval.type",
      "value": "uint",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.interval.perm",
      "value": "0o644",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 3
      }
    },
    {
      "key": "params.interval.default",
      "value": "249",
      "origin": "derived",
      "from": {
        "rule": "source initializer"
      }
    },
    {
      "key": "params.verbose.object",
      "value": "kshrink_slabd",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.verbose.type",
      "value": "bool",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.verbose.perm",
      "value": "0o644",
      "origin": "derived",
      "from": {
        "file": "mm/kshrink_slabd/main.rs",
        "line": 4
      }
    },
    {
      "key": "params.verbose.default",
      "value": "false",
      "origin": "derived",
      "from": {
        "rule": "source initializer"
      }
    },
    {
      "key": "license.spdx",
      "value": "GPL-2.0-only",
      "origin": "derived",
      "from": {
        "file": "main.rs",
        "line": 1
      }
    }
  ]
}"#,
    )
    .unwrap();
    assert_eq!(derived, expected, "{derived:#}");
}

#[test]
fn explain_reports_a_visibility_the_feature_sets() {
    let (root, vendor, home) = two_vendor_case("explain-own-visibility");
    let dir = vendor.to_str().unwrap();
    // A public feature in the private member lunar-x.
    let manifest = vendor.join("oems/x/b/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("visibility = \"public\"\n{text}")).unwrap();

    let output = lunar_with_home(
        &root,
        &home,
        &["explain", "oems/x/b", "--json", "--vendor-dir", dir],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["definition"]["vendor"]["id"], "lunar-x");
    assert_eq!(value["definition"]["vendor"]["visibility"], "public");
    assert_eq!(
        value["definition"]["vendor"]["visibility_source"],
        "feature"
    );

    let human = lunar_with_home(&root, &home, &["explain", "oems/x/b", "--vendor-dir", dir]);
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    assert!(
        stdout(&human).starts_with(
            "feature oems/x/b\n  vendor:     lunar-x\n  visibility: public (set by the feature)\n"
        ),
        "{human:?}"
    );
}

#[test]
fn check_all_reports_sections_in_one_shape() {
    let (root, vendor, home) = two_vendor_case("check-all");
    let dir = vendor.to_str().unwrap();
    let run = || {
        lunar_with_home(
            &root,
            &home,
            &[
                "check",
                "--all",
                "--only",
                "vendor",
                "--offline",
                "--json",
                "--vendor-dir",
                dir,
            ],
        )
    };
    let output = run();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["status"], "pass");
    assert_eq!(value["strict"], false);
    let sections = value["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["name"], "vendor");
    assert_eq!(sections[0]["input"], "vendor-dir");

    // A lunar feature may not require a feature of the member.
    let manifest = vendor.join("core/a/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace(
            "[preset]",
            "[relations]\nrequires = [\"oems/x/b\"]\n[preset]",
        ),
    )
    .unwrap();
    let output = run();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(value["status"], "fail");
    let problem = value["sections"][0]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "E-REL")
        .cloned()
        .unwrap_or_else(|| panic!("{value}"));
    for key in [
        "code", "level", "vendor", "subject", "file", "line", "message", "hint", "next",
    ] {
        assert!(problem.get(key).is_some(), "{key}: {problem}");
    }
    assert_eq!(problem["level"], "error");
    assert_eq!(problem["subject"], "core/a");
}

#[test]
fn profile_check_uses_the_emitted_feature_fragment_for_defconfig() {
    let root = copied_project("profile-lint-project");
    let profiles = root.join("profiles");
    fs::remove_dir_all(&profiles).unwrap();
    fs::create_dir(&profiles).unwrap();
    let vendor = tmp("profile-lint-vendor");
    for (name, enabled) in [("off", false), ("on", true)] {
        let feature = vendor.join("core").join(name);
        fs::create_dir_all(&feature).unwrap();
        fs::write(feature.join("manifest.toml"), format!(
            "name = {name:?}\nlicense = {{spdx = 'GPL-2.0-only'}}\n[origin]\nkind = 'original'\n[support]\nmodes = ['builtin']\nbranches = ['*']\n[preset]\nenable = {enabled}\n",
        )).unwrap();
        fs::write(feature.join("config.toml"), "[enable]\n").unwrap();
        fs::write(feature.join("README.md"), "# Test\n\nThe test option.\n").unwrap();
        fs::write(feature.join("build.toml"), "").unwrap();
    }
    fs::write(profiles.join("enable.toml"),
        "name = 'enable'\nsource = 'android16-6.12'\nfeatures = ['core/off', 'core/on']\n[defconfig]\nLUNAR_CORE_OFF = 'y'\nLUNAR_CORE_ON = 'y'\n",
    ).unwrap();
    let home = tmp("profile-lint-home");
    let dir = vendor.to_str().unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--strict",
            "--only",
            "profiles",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let report = json(&output);
    let section = &report["sections"][0];
    assert_eq!(section["errors"], 1, "{report}");
    let findings = section["problems"].as_array().unwrap();
    let [finding] = findings.as_slice() else {
        panic!("{report}")
    };
    assert_eq!(finding["code"], "W-REDUNDANT", "{report}");
    assert_eq!(finding["file"], "profiles/enable.toml", "{report}");
    assert_eq!(finding["line"], 6, "{report}");

    let shown = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "profile",
            "show",
            "enable",
            "--resolved",
            "--vendor-dir",
            dir,
        ],
    );
    assert!(shown.status.success(), "{shown:?}");
    let shown = json(&shown);
    assert_eq!(
        shown["config"][0]["line"], "CONFIG_LUNAR_CORE_OFF=n",
        "{shown}"
    );
    assert_eq!(
        shown["config"][2]["line"], "CONFIG_LUNAR_CORE_OFF=y",
        "{shown}"
    );
}

#[test]
fn a_tag_derived_source_still_selects_the_device_branch() {
    let root = copied_project("tag-device-project");
    let profile = root.join("profiles/aurora-android17-6.18.toml");
    let text = fs::read_to_string(&profile).unwrap();
    let without_source = text.replace("source = \"android17-6.18\"\n", "");
    fs::write(&profile, &without_source).unwrap();
    let args = ["--json", "profile", "show", "aurora-android17-6.18"];
    let output = lunar_in(&root, &args);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["profile"]["source"], "android17-6.18");

    let wrong_branch = without_source.replace("android17-6.18-2026-06_r66", "android16-6.12-test");
    fs::write(profile, wrong_branch).unwrap();
    let error = error_document(&lunar_in(&root, &args), "config.invalid", 4);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not match device aurora")
    );
}

#[test]
fn check_all_reads_the_format_entries() {
    let (root, vendor, home) = two_vendor_case("format-entries");
    let dir = vendor.to_str().unwrap();
    // Imported code without a license line.
    fs::create_dir_all(vendor.join("oems/x/b/upstream")).unwrap();
    fs::write(vendor.join("oems/x/b/upstream/a.h"), "extern int a;\n").unwrap();
    let run = || {
        let output = lunar_with_home(
            &root,
            &home,
            &[
                "--json",
                "check",
                "--all",
                "--strict",
                "--only",
                "vendor",
                "--only",
                "allow",
                "--vendor-dir",
                dir,
            ],
        );
        let value = json(&output);
        let codes = |section: usize| -> Vec<String> {
            value["sections"][section]["problems"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["code"].as_str().unwrap().to_string())
                .filter(|code| code == "W-SPDX" || code.contains("ALLOW"))
                .collect()
        };
        (output.status.code(), codes(0), codes(1), value)
    };
    let (_, vendor_codes, allow_codes, value) = run();
    assert_eq!(vendor_codes, ["W-SPDX"], "{value}");
    assert!(allow_codes.is_empty(), "{value}");
    let entry = |scope: &str, expires: &str| {
        let permanent = if expires == "never" {
            "    permanent_reason = \"kept as upstream wrote it\",\n    reviewed = \"2026-11-21\",\n"
        } else {
            ""
        };
        format!(
            "  {{\n    check = \"imported\",\n    expires = \"{expires}\",\n{permanent}    reason = \"upstream code\",\n    scope = \"{scope}\",\n  }},\n"
        )
    };
    fs::create_dir_all(vendor.join("oems/x/allow")).unwrap();
    let write = |entries: &[String]| {
        fs::write(
            vendor.join("oems/x/allow/format.toml"),
            format!("allow = [\n{}]\n", entries.join("\n")),
        )
        .unwrap()
    };
    // The entry covers the file: no W-SPDX, and the entry is used.
    write(&[entry("oems/x/b/upstream/*.h", "never")]);
    let (code, vendor_codes, allow_codes, value) = run();
    assert_eq!(code, Some(0), "{value}");
    assert!(vendor_codes.is_empty() && allow_codes.is_empty(), "{value}");
    assert_eq!(value["allow"]["by_check"]["imported"], 1, "{value}");
    // A glob that matches no file is unused.
    write(&[
        entry("oems/x/b/upstream/*.h", "never"),
        entry("oems/x/b/upstream/*.c", "never"),
    ]);
    let (code, vendor_codes, allow_codes, value) = run();
    assert_eq!(code, Some(4), "{value}");
    assert!(vendor_codes.is_empty(), "{value}");
    assert_eq!(allow_codes, ["W-ALLOW-UNUSED"], "{value}");
    // Imported code is a lasting fact: a date is a schema error, and the entry does not
    // apply.
    write(&[entry("oems/x/b/upstream/*.h", "2027-01-31")]);
    let (code, vendor_codes, allow_codes, value) = run();
    assert_eq!(code, Some(4), "{value}");
    assert_eq!(vendor_codes, ["W-SPDX"], "{value}");
    assert_eq!(allow_codes, ["E-ALLOW-SCHEMA"], "{value}");
    // Another vendor's entry does not reach the member's files.
    fs::remove_file(vendor.join("oems/x/allow/format.toml")).unwrap();
    fs::create_dir_all(vendor.join("allow")).unwrap();
    fs::write(
        vendor.join("allow/format.toml"),
        format!("allow = [\n{}]\n", entry("**", "never")),
    )
    .unwrap();
    let (_, vendor_codes, _, value) = run();
    assert_eq!(vendor_codes, ["W-SPDX"], "{value}");
    let _ = fs::remove_dir_all(&vendor);
}

#[test]
fn imported_entries_cover_w_spdx_when_a_profile_is_resolved() {
    let (root, vendor, home) = two_vendor_case("imported-build");
    let dir = vendor.to_str().unwrap();
    // Imported code without a license line, in a feature that two-a selects.
    fs::create_dir_all(vendor.join("core/a/upstream")).unwrap();
    fs::write(vendor.join("core/a/upstream/a.h"), "extern int a;\n").unwrap();
    // CI keeps lints at deny: W-SPDX fails the plan unless an entry covers it.
    let plan = || {
        lunar_command(
            &root,
            &home,
            &["build", "two-a", "--plan", "--json", "--vendor-dir", dir],
        )
        .env("CI", "1")
        .output()
        .unwrap()
    };
    let output = plan();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("W-SPDX"),
        "{output:?}"
    );
    fs::create_dir_all(vendor.join("allow")).unwrap();
    fs::write(
        vendor.join("allow/format.toml"),
        "allow = [\n  {\n    check = \"imported\",\n    expires = \"never\",\n    permanent_reason = \"kept as upstream wrote it\",\n    reason = \"upstream code\",\n    reviewed = \"2026-11-21\",\n    scope = \"core/a/upstream/*.h\",\n  },\n]\n",
    )
    .unwrap();
    let output = plan();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("W-SPDX"),
        "{output:?}"
    );
    let _ = fs::remove_dir_all(&vendor);
}

/// Makes the vendor tree `vendor` provide the Rust runtime: `rust/lunar`
/// declares `rust_runtime` with the plugin `lunar-rust`, which the root
/// vendor declares as a copy of the echo fixture of the scan stage.
fn scan_runtime(vendor: &Path) {
    let toml = vendor.join("vendor.toml");
    let text = fs::read_to_string(&toml).unwrap();
    fs::write(&toml, format!("{text}plugins = [\"plugins/lunar-rust\"]\n")).unwrap();
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/scan-plugins/lunar-rust-echo"),
        &vendor.join("plugins/lunar-rust"),
    );
    fs::create_dir_all(vendor.join("rust/lunar")).unwrap();
    fs::write(
        vendor.join("rust/lunar/manifest.toml"),
        "name = \"Lunar crate\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n",
    )
    .unwrap();
}

#[test]
fn check_all_refuses_a_feature_in_a_members_exemption_directory() {
    if !bwrap_or_skip("check_all_refuses_a_feature_in_a_members_exemption_directory") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("allow-unit");
    let dir = vendor.to_str().unwrap();
    scan_runtime(&vendor);
    // A feature of the in-scope member lunar-x rooted in its allow/.
    let unit = vendor.join("oems/x/allow/f");
    fs::create_dir_all(&unit).unwrap();
    fs::write(
        unit.join("manifest.toml"),
        "name = \"f\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
    )
    .unwrap();
    fs::write(unit.join("README.md"), "# f\n\nFixture option f.\n").unwrap();
    fs::write(unit.join("lib.rs"), "// SENTINEL_ALLOW\n").unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--only",
            "vendor",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    assert_eq!(output.status.code(), Some(4), "{value}");
    let problems = value["sections"][0]["problems"].as_array().unwrap();
    assert!(
        problems.iter().any(|p| p["code"] == "config.invalid"
            && p["message"].as_str().unwrap().contains(
                "feature oems/x/allow/f is in oems/x/allow/, the exemption entries of a vendor"
            )),
        "{value}"
    );
    let _ = fs::remove_dir_all(&vendor);
}

#[test]
fn an_ungated_use_of_a_runtime_facade_requires_the_feature_that_gates_it() {
    if !bwrap_or_skip("an_ungated_use_of_a_runtime_facade_requires_the_feature_that_gates_it") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("facade-derived");
    let dir = vendor.to_str().unwrap();
    scan_runtime(&vendor);
    // The runtime's crate root exposes `walt` only with core/a enabled.
    write_feature(
        &vendor,
        "rust/lunar",
        &[
            ("README.md", "# Fixture\n\nProvide the test Rust crate.\n"),
            ("config.toml", "[enable]\n"),
            ("build.toml", ""),
            (
                "src/lib.rs",
                "// SPDX-License-Identifier: GPL-2.0-only\n#[cfg(CONFIG_LUNAR_CORE_A)]\npub mod walt;\n",
            ),
            (
                "src/walt.rs",
                "// SPDX-License-Identifier: GPL-2.0-only\npub fn boost() {}\n",
            ),
        ],
    );
    let consumer = |relations: &str| {
        write_feature(
            &vendor,
            "core/user",
            &[
                (
                    "manifest.toml",
                    &explain_manifest("User", "kind = \"original\"", relations),
                ),
                ("config.toml", "[enable]\n"),
                ("README.md", "# Fixture\n\nUses walt.\n"),
                (
                    "main.rs",
                    "// SPDX-License-Identifier: GPL-2.0\nuse lunar::walt::boost;\n",
                ),
                (
                    "build.toml",
                    "object = [\n  {\n    name = \"user\",\n    glue = true,\n    sources = [\"main.rs\"],\n    when = \"enable\",\n  },\n]\n",
                ),
            ],
        );
    };
    consumer("");
    let (_, derived) = explain_derived(&root, &home, &vendor, "core/user");
    let requires: Vec<&serde_json::Value> = derived["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["key"] == "relations.requires")
        .collect();
    assert_eq!(requires.len(), 2, "{derived:#}");
    assert_eq!(requires[0]["value"], "rust/lunar");
    assert_eq!(
        *requires[1],
        serde_json::json!({
            "key": "relations.requires",
            "value": "core/a",
            "origin": "derived",
            "from": { "file": "main.rs", "line": 2 },
        }),
    );
    // Written as well, the derived entry is reported as redundant.
    consumer("[relations]\nrequires = [\"core/a\"]\n");
    support::index(&vendor);
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--only",
            "vendor",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    let redundant: Vec<&serde_json::Value> = value["sections"][0]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["code"] == "W-REDUNDANT" && p["subject"] == "core/user")
        .filter(|p| {
            p["message"]
                .as_str()
                .unwrap()
                .contains("relations.requires")
        })
        .collect();
    assert_eq!(redundant.len(), 1, "{value}");
    assert_eq!(redundant[0]["file"], "core/user/manifest.toml");
    assert_eq!(
        redundant[0]["message"],
        "`relations.requires: core/a` is the value derived from main.rs:2; remove it"
    );
    let _ = fs::remove_dir_all(&vendor);
}

#[test]
fn check_all_counts_unsafe_against_the_vendor_budgets() {
    if !bwrap_or_skip("check_all_counts_unsafe_against_the_vendor_budgets") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("unsafe-budget");
    let dir = vendor.to_str().unwrap();
    scan_runtime(&vendor);
    fs::write(
        vendor.join("rust/lunar/README.md"),
        "# Fixture\n\nProvide the test Rust crate.\n",
    )
    .unwrap();
    fs::write(vendor.join("rust/lunar/config.toml"), "[enable]\n").unwrap();
    fs::write(vendor.join("rust/lunar/build.toml"), "").unwrap();
    fs::write(
        vendor.join("oems/x/b/lib.rs"),
        "// SPDX-License-Identifier: GPL-2.0-only\npub unsafe fn raw() {} // ECHO_UNSAFE\n",
    )
    .unwrap();
    let run_with = |strict: bool, extra: &[&str]| {
        let mut args = vec!["--json"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[
            "check",
            "--all",
            "--only",
            "vendor",
            "--only",
            "allow",
            "--vendor-dir",
            dir,
        ]);
        if strict {
            args.push("--strict");
        }
        let output = lunar_with_home(&root, &home, &args);
        let value = json(&output);
        let codes = |section: usize| -> Vec<String> {
            value["sections"][section]["problems"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["code"].as_str().unwrap().to_string())
                .filter(|code| {
                    code.contains("BUDGET") || code.contains("ALLOW") || code == "E-RUST"
                })
                .collect()
        };
        (output.status.code(), codes(0), codes(1), value)
    };
    let run = |strict: bool| run_with(strict, &[]);
    // No entry: budget 0.
    let (code, vendor_codes, allow_codes, value) = run(false);
    assert_eq!(code, Some(4), "{value}");
    assert_eq!(vendor_codes, ["E-BUDGET"], "{value}");
    assert!(allow_codes.is_empty(), "{value}");
    let problem = value["sections"][0]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "E-BUDGET")
        .unwrap();
    assert_eq!(problem["subject"], "oems/x/b");
    assert_eq!(problem["vendor"], "lunar-x");
    assert_eq!(problem["file"], "oems/x/b/lib.rs");
    assert_eq!(problem["line"], 2);
    let budget = |body: &str| {
        format!(
            "budget = [\n  {{\n    check = \"unsafe\",\n    expires = \"never\",\n{body}    permanent_reason = \"calls C\",\n    reason = \"the FFI calls\",\n    reviewed = \"2026-11-21\",\n    scope = \"oems/x/b\",\n  }},\n]\n"
        )
    };
    let items = |items: &str| format!("    items = {{\n{items}    }},\n");
    fs::create_dir_all(vendor.join("oems/x/allow")).unwrap();
    let write = |text: String| fs::write(vendor.join("oems/x/allow/unsafe.toml"), text).unwrap();
    // The budget the file needs.
    write(budget(&items("      \"lib.rs\" = 1,\n")));
    let (code, vendor_codes, allow_codes, value) = run(true);
    assert_eq!(code, Some(0), "{value}");
    assert!(vendor_codes.is_empty() && allow_codes.is_empty(), "{value}");
    assert_eq!(value["allow"]["by_check"]["unsafe"], 1, "{value}");
    // One more than the count: the budget is the count, so slack is an error by default,
    // with lints lowered on the command line or in [lints], and under --strict.
    write(budget(&items("      \"lib.rs\" = 2,\n")));
    let (code, vendor_codes, _, value) = run(false);
    assert_eq!(
        (code, vendor_codes),
        (Some(4), vec!["E-BUDGET".to_string()]),
        "{value}"
    );
    let problem = &value["sections"][0]["problems"][0];
    assert_eq!(problem["file"], "oems/x/allow/unsafe.toml");
    assert_eq!(problem["level"], "error");
    assert!(
        problem["message"]
            .as_str()
            .unwrap()
            .contains("is below the budget 2; the budget is the count: run \"lunar vendor bless\" and review the diff"),
        "{value}"
    );
    for extra in [&["--warn", "lints"][..], &["--warn", "W-BUDGET-SLACK"]] {
        let (code, vendor_codes, _, value) = run_with(false, extra);
        assert_eq!(
            (code, vendor_codes),
            (Some(4), vec!["E-BUDGET".to_string()]),
            "{value}"
        );
    }
    // An error is never lowered.
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "--warn",
            "E-BUDGET",
            "check",
            "--all",
            "--only",
            "vendor",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(json(&output)["error"]["code"], "cli.usage", "{output:?}");
    let config = root.join("lunar.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{original}\n[lints]\nW-BUDGET-SLACK = \"allow\"\nlints = \"warn\"\n"),
    )
    .unwrap();
    let (code, vendor_codes, _, value) = run(false);
    assert_eq!(
        (code, vendor_codes),
        (Some(4), vec!["E-BUDGET".to_string()]),
        "{value}"
    );
    fs::write(&config, original).unwrap();
    let (code, vendor_codes, _, value) = run(true);
    assert_eq!(
        (code, vendor_codes),
        (Some(4), vec!["E-BUDGET".to_string()]),
        "{value}"
    );
    // A file that does not exist is an unused part of the entry.
    write(budget(&items(
        "      \"gone.rs\" = 1,\n      \"lib.rs\" = 1,\n",
    )));
    let (code, vendor_codes, allow_codes, value) = run(false);
    assert_eq!(code, Some(4), "{value}");
    assert!(vendor_codes.is_empty(), "{value}");
    assert_eq!(allow_codes, ["W-ALLOW-UNUSED"], "{value}");
    assert_eq!(run(true).0, Some(4));
    // A listed 0 says nothing; a value is no per-file budget.
    write(budget(&items(
        "      \"lib.rs\" = 1,\n      \"zero.rs\" = 0,\n",
    )));
    fs::write(vendor.join("oems/x/b/zero.rs"), "fn safe() {}\n").unwrap();
    let (code, _, allow_codes, value) = run(false);
    assert_eq!(
        (code, allow_codes),
        (Some(4), vec!["E-ALLOW-SCHEMA".to_string()]),
        "{value}"
    );
    write(budget("    value = 1,\n"));
    let (code, vendor_codes, allow_codes, value) = run(false);
    assert_eq!(code, Some(4), "{value}");
    assert_eq!(allow_codes, ["E-ALLOW-SCHEMA"], "{value}");
    // The entry is not applied, so the file is over budget 0.
    assert_eq!(vendor_codes, ["E-BUDGET"], "{value}");
    // Reasons left out by a feature without an FFI boundary: the allow section rejects
    // the entry, and the vendor section alone does not apply it either.
    write(budget(&items("      \"lib.rs\" = 1,\n")).replace(
        "    permanent_reason = \"calls C\",\n    reason = \"the FFI calls\",\n",
        "",
    ));
    let (code, _, allow_codes, value) = run(false);
    assert_eq!(
        (code, allow_codes),
        (Some(4), vec!["E-ALLOW-SCHEMA".to_string()]),
        "{value}"
    );
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "check",
            "--all",
            "--only",
            "vendor",
            "--vendor-dir",
            dir,
        ],
    );
    let value = json(&output);
    assert_eq!(output.status.code(), Some(4), "{value}");
    let problems = value["sections"][0]["problems"].as_array().unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p["code"] == "E-BUDGET" && p["file"] == "oems/x/b/lib.rs"),
        "{value}"
    );
    write(budget(&items("      \"lib.rs\" = 1,\n")));
    fs::remove_file(vendor.join("oems/x/b/zero.rs")).unwrap();

    // A macro style exemption is used while the feature breaks the rule.
    fs::write(
        vendor.join("oems/x/allow/macro-style.toml"),
        "allow = [\n  {\n    check = \"macro-style\",\n    expires = \"never\",\n    permanent_reason = \"generated\",\n    reason = \"a handler body\",\n    reviewed = \"2026-11-21\",\n    scope = \"oems/x/b\",\n  },\n]\n",
    )
    .unwrap();
    let (code, vendor_codes, allow_codes, value) = run(false);
    assert_eq!(code, Some(4), "{value}");
    assert!(vendor_codes.is_empty(), "{value}");
    assert_eq!(allow_codes, ["W-ALLOW-UNUSED"], "{value}");
    let style = vendor.join("oems/x/b/style.rs");
    fs::write(
        &style,
        "// SPDX-License-Identifier: GPL-2.0\nuse lunar::hook;\n",
    )
    .unwrap();
    // The echo plugin reports the violation the real one finds there.
    let answers = vendor.join("plugins/lunar-rust/answers");
    fs::create_dir_all(&answers).unwrap();
    fs::write(
        answers.join("oems__x__b.json"),
        r#"{"facts": {"macro_style": {"status": "complete", "value": {"violations": [{"path": "style.rs", "line": 2, "message": "import lunar::hook by path"}]}}}}"#,
    )
    .unwrap();
    let (code, vendor_codes, allow_codes, value) = run(true);
    assert_eq!(code, Some(0), "{value}");
    assert!(vendor_codes.is_empty() && allow_codes.is_empty(), "{value}");
    fs::remove_file(vendor.join("oems/x/allow/macro-style.toml")).unwrap();
    let (code, vendor_codes, _, value) = run(false);
    assert_eq!(
        (code, vendor_codes),
        (Some(4), vec!["E-RUST".to_string()]),
        "{value}"
    );
}

/// `check --all` hands the scan plugin every feature in the runtime's scope,
/// not only those a profile selects: an answer that leaves one out fails.
#[test]
fn check_all_fails_when_the_scan_leaves_out_a_feature_no_profile_selects() {
    if !bwrap_or_skip("check_all_fails_when_the_scan_leaves_out_a_feature_no_profile_selects") {
        return;
    }
    let (root, vendor, home) = two_vendor_case("scan-unselected");
    let dir = vendor.to_str().unwrap();
    scan_runtime(&vendor);
    let unselected = vendor.join("oems/x/u");
    fs::create_dir_all(&unselected).unwrap();
    fs::write(
        unselected.join("manifest.toml"),
        "name = \"oems/x/u\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"android14-6.1\"]\n",
    )
    .unwrap();
    fs::write(
        unselected.join("README.md"),
        "# U\n\nNo profile selects it.\n",
    )
    .unwrap();
    fs::write(
        unselected.join("lib.rs"),
        "// SPDX-License-Identifier: GPL-2.0-only\npub fn u() {}\n",
    )
    .unwrap();
    let failed = || {
        let output = lunar_with_home(
            &root,
            &home,
            &[
                "--json",
                "check",
                "--all",
                "--only",
                "vendor",
                "--vendor-dir",
                dir,
            ],
        );
        let value = json(&output);
        value["sections"][0]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["code"] == "plugin.hook_failed")
            .map(|p| p["message"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(failed(), Vec::<String>::new());
    fs::write(
        vendor.join("plugins/lunar-rust/knobs.json"),
        "{\"drop_unit\": \"oems/x/u\"}",
    )
    .unwrap();
    let found = failed();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("it does not answer for unit oems/x/u"),
        "{found:?}"
    );
}

#[test]
fn expiring_entries_follow_the_level_rules() {
    let (root, vendor, home) = two_vendor_case("allow-expiring");
    let dir = vendor.to_str().unwrap();
    let expires = lunar_core::source::version::Date::today_utc().add_days(10);
    fs::create_dir_all(root.join("allow")).unwrap();
    fs::write(
        root.join("allow/build.toml"),
        format!(
            "allow = [\n  {{\n    check = \"protected-exports\",\n    expires = \"{expires}\",\n    item = \"remove_protected_exports\",\n    reason = \"vendor modules export symbols that GKI protects\",\n    scope = \"lunar.toml\",\n  }},\n]\n"
        ),
    )
    .unwrap();
    // The switch the entry exempts is on in the fixture: the entry is used.
    let config = root.join("lunar.toml");
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("remove_protected_exports = true"), "{text}");
    let run = |args: &[&str]| {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["check", "--all", "--only", "allow", "--vendor-dir", dir]);
        let output = lunar_with_home(&root, &home, &all);
        (output.status.code(), json(&output))
    };
    // A note in the allow section, with the entry in the summary.
    let (code, value) = run(&[]);
    assert_eq!(code, Some(0), "{value}");
    let problems = value["sections"][0]["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{value}");
    assert_eq!(problems[0]["code"], "N-ALLOW-EXPIRING", "{value}");
    assert_eq!(problems[0]["level"], "note", "{value}");
    assert_eq!(problems[0]["file"], "allow/build.toml", "{value}");
    assert_eq!(value["allow"]["expiring"][0]["days_left"], 10, "{value}");
    // --allow hides it and counts it.
    let (code, value) = run(&["--allow", "N-ALLOW-EXPIRING"]);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(
        value["sections"][0]["problems"],
        serde_json::json!([]),
        "{value}"
    );
    assert_eq!(value["suppressed"]["N-ALLOW-EXPIRING"], 1, "{value}");
    assert_eq!(value["allow"]["expiring"], serde_json::json!([]), "{value}");
    // [lints] can make it an error.
    fs::write(
        &config,
        format!("{text}\n[lints]\nN-ALLOW-EXPIRING = \"deny\"\n"),
    )
    .unwrap();
    let (code, value) = run(&[]);
    assert_eq!(code, Some(4), "{value}");
    assert_eq!(
        value["sections"][0]["problems"][0]["level"], "error",
        "{value}"
    );
    let _ = fs::remove_dir_all(&vendor);
}

#[test]
fn allow_section_checks_the_entries_of_both_repositories() {
    let (root, vendor, home) = two_vendor_case("allow");
    let dir = vendor.to_str().unwrap();
    // The test's own entry and lunar.toml settings, independent of the
    // repository's.
    let entry = concat!(
        "# A test entry.\n",
        "\n",
        "allow = [\n",
        "  {\n",
        "    check = \"protected-exports\",\n",
        "    expires = \"never\",\n",
        "    item = \"remove_protected_exports\",\n",
        "    permanent_reason = \"stock vendor modules need the symbols\",\n",
        "    reason = \"vendor modules export symbols that GKI protects\",\n",
        "    reviewed = \"2026-01-01\",\n",
        "    scope = \"lunar.toml\",\n",
        "  },\n",
        "]\n",
    );
    fs::create_dir_all(root.join("allow")).unwrap();
    fs::write(root.join("allow/build.toml"), entry).unwrap();
    let config = root.join("lunar.toml");
    let set_config = |review_after: &str, remove: bool| {
        let text = fs::read_to_string(&config).unwrap();
        let mut set = 0;
        let lines: Vec<String> = text
            .lines()
            .map(|line| {
                if line.starts_with("review_after =") {
                    set += 1;
                    format!("review_after = \"{review_after}\"")
                } else if line.starts_with("remove_protected_exports =") {
                    set += 1;
                    format!("remove_protected_exports = {remove}")
                } else {
                    line.to_string()
                }
            })
            .collect();
        assert_eq!(
            set, 2,
            "lunar.toml lacks review_after or remove_protected_exports"
        );
        fs::write(&config, lines.join("\n") + "\n").unwrap();
    };
    set_config("2026-01-01", true);
    let run = |args: &[&str]| {
        let mut all = vec![
            "--json",
            "check",
            "--all",
            "--only",
            "allow",
            "--vendor-dir",
            dir,
        ];
        all.extend_from_slice(args);
        lunar_with_home(&root, &home, &all)
    };
    let codes = |value: &serde_json::Value| -> Vec<String> {
        value["sections"][0]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["code"].as_str().unwrap().to_string())
            .collect()
    };
    let output = run(&["--strict"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["sections"][0]["name"], "allow");
    assert_eq!(value["allow"]["total"], 1, "{value}");
    assert_eq!(value["allow"]["permanent"][0]["check"], "protected-exports");
    // The text counts the permanent entries; -v lists them.
    let text_of = |verbose: &[&str]| {
        let mut all = verbose.to_vec();
        all.extend_from_slice(&["check", "--all", "--only", "allow", "--vendor-dir", dir]);
        stdout(&lunar_with_home(&root, &home, &all))
    };
    let text = text_of(&[]);
    assert!(
        text.contains(
            "allow permanent: 1 entry in 1 check (protected-exports 1); lunar allow list --permanent lists them\n"
        ),
        "{text}"
    );
    let text = text_of(&["-v"]);
    assert!(
        text.contains("allow permanent protected-exports "),
        "{text}"
    );
    assert!(!text.contains("allow permanent: "), "{text}");

    // A build check in a vendor's allow/ is a format error of that vendor.
    fs::create_dir_all(vendor.join("oems/x/allow")).unwrap();
    fs::write(vendor.join("oems/x/allow/x.toml"), entry).unwrap();
    let output = run(&[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(codes(&value), ["E-ALLOW-SCHEMA"], "{value}");
    let problem = &value["sections"][0]["problems"][0];
    assert_eq!(problem["vendor"], "lunar-x");
    assert_eq!(problem["file"], "oems/x/allow/x.toml");
    assert_eq!(problem["line"], 4);
    fs::remove_dir_all(vendor.join("oems/x/allow")).unwrap();

    // The switch it exempts is off: the entry is unused. A review date after
    // the entry's review is overdue. Both are lints: errors unless lowered,
    // and errors under --strict whatever lowers them.
    set_config("2026-01-02", false);
    let output = run(&[]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(
        codes(&value),
        ["W-ALLOW-REVIEW", "W-ALLOW-UNUSED"],
        "{value}"
    );
    let lowered = run(&["--warn", "lints"]);
    assert_eq!(lowered.status.code(), Some(0), "{lowered:?}");
    let value = json(&lowered);
    assert_eq!(
        value["sections"][0]["problems"][0]["level"], "warning",
        "{value}"
    );
    assert_eq!(
        value["sections"][0]["problems"][0]["downgraded"], true,
        "{value}"
    );
    assert_eq!(run(&["--strict", "--warn", "lints"]).status.code(), Some(4));

    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "allow",
            "list",
            "--permanent",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["schema_version"], 2);
    assert_eq!(value["entries"].as_array().unwrap().len(), 1, "{value}");
    assert!(value["entries"][0]["days_left"].is_null());
    assert_eq!(value["problems"].as_array().unwrap().len(), 2, "{value}");
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "--json",
            "allow",
            "list",
            "--expiring",
            "30",
            "--vendor-dir",
            dir,
        ],
    );
    assert_eq!(json(&output)["entries"].as_array().unwrap().len(), 0);
}

#[test]
fn doctor_json_has_a_schema_version_and_a_hint_per_check() {
    let output = lunar(&["--json", "doctor"]);
    let doc = json(&output);
    assert_eq!(doc["schema_version"], 1, "{doc}");
    let checks = doc["checks"].as_array().unwrap();
    for name in [
        "rustfmt",
        "clippy",
        "tombi",
        "clang-format",
        "perl",
        "python3",
        "tomli",
    ] {
        assert!(checks.iter().any(|c| c["name"] == name), "{name} missing");
    }
    let dev_tools = [
        "rustfmt",
        "clippy",
        "tombi",
        "clang-format",
        "perl",
        "python3",
        "tomli",
    ];
    for check in checks {
        let hint = check.get("hint").expect("every check has a hint field");
        // An ok check has no hint; a development tool that is not ok says how to fix it.
        if check["status"] == "ok" {
            assert!(hint.is_null(), "{check}");
        } else if dev_tools.iter().any(|t| check["name"] == *t) {
            assert!(hint.is_string(), "{check}");
        }
    }
    for name in dev_tools {
        assert!(checks.iter().any(|c| c["name"] == name), "{name} missing");
    }
}

/// The minimal project of `tests/fixtures/external-project` loads with
/// `--project` from another directory: its profile extends one in a
/// subdirectory of `profiles/`.
#[test]
fn an_external_project_loads_and_extends() {
    let project = workspace().join("tests/fixtures/external-project");
    let elsewhere = tmp("external-project-cwd");
    fs::create_dir_all(&elsewhere).unwrap();
    let run = |args: &[&str]| {
        lunar_command(&project, &tmp("external-project-home"), args)
            .current_dir(&elsewhere)
            .output()
            .unwrap()
    };
    let output = run(&["--json", "profile", "show", "gki-android16-6.12-min"]);
    assert!(output.status.success(), "{output:?}");
    let profile = &json(&output)["profile"];
    assert_eq!(profile["extends"], "base/android16-6.12");
    assert_eq!(profile["source"], "android16-6.12");
    assert_eq!(profile["targets"], serde_json::json!(["Image"]));
    assert_eq!(profile["features"], serde_json::json!(["core/info"]));

    let output = run(&["--json", "sources", "list"]);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout(&output).contains("android16-6.12"), "{output:?}");
}

/// The preflight fails `lunar build` (and `--plan`) before anything is
/// fetched, with the place, the rule and the fix of the first error.
#[test]
fn preflight_errors_stop_the_build_before_anything_is_fetched() {
    const SLOT: &str = "mem_cgroup.android_oem_data1[0]";
    let root = copied_project("preflight-project");
    let vendor = tmp("preflight-vendor");
    let home = tmp("preflight-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    for (id, extra) in [
        ("r", "[stock]\nreplaces = [\"ghost\"]\n".to_string()),
        ("s", format!("[kmi]\nslots = [\"{SLOT}\"]\n")),
    ] {
        let dir = vendor.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.toml"), format!(
            "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n{extra}[preset]\nenable = true\n"
        )).unwrap();
        fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        fs::write(dir.join("build.toml"), "").unwrap();
    }
    // A builtin replacement keeps the stock module from loading through
    // the vendor's module blocklist plugin and its feature.
    copy_dir(
        &workspace().join("tests/fixtures/vendor-v2/core/blocklist"),
        &vendor.join("core/blocklist"),
    );
    copy_dir(
        &workspace().join("tests/fixtures/vendor-v2/plugins/module-blocklist"),
        &vendor.join("plugins/module-blocklist"),
    );
    fs::copy(
        workspace().join("tests/fixtures/vendor-v2/vendor.toml"),
        vendor.join("vendor.toml"),
    )
    .unwrap();
    if !bwrap_or_skip("preflight_errors_stop_the_build_before_anything_is_fetched") {
        return;
    }
    for dir in [
        "boards/soc/v",
        "boards/oem/fixture/os",
        "boards/device/fixture/stock",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("boards/soc/v/fixture.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/oem.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/os/os1.toml"), "").unwrap();
    fs::write(
        root.join("boards/device/fixture/device.toml"),
        format!("soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\nvendor_slots = {{ zram = [\"{SLOT}\"] }}\n"),
    )
    .unwrap();
    fs::write(
        root.join("boards/device/fixture/stock/1.0.toml"),
        "os = \"os1\"\n",
    )
    .unwrap();
    for (profile, feature) in [("pf-replace", "r"), ("pf-slot", "s")] {
        fs::write(
            root.join(format!("profiles/{profile}.toml")),
            format!("name = \"{profile}\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\nfeatures = [{{ name = \"{feature}\", mode = \"builtin\" }}]\n"),
        )
        .unwrap();
    }
    let set = home.join("modules/fixture-1.0");
    fs::create_dir_all(set.join("vendor_dlkm")).unwrap();
    fs::write(set.join("vendor_dlkm/modules.load"), "zram.ko\n").unwrap();
    let meta = |flavor: &str| {
        format!(
            "name = \"fixture-1.0\"\nflavor = \"{flavor}\"\nkmi = \"android16-6.12:6\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\n\n[partitions.vendor_dlkm]\nmodules = 1\nload_lines = 1\n[partitions.vendor_dlkm.module_sha256]\n\"zram.ko\" = \"{}\"\n[partitions.vendor_dlkm.list_sha256]\n",
            "0".repeat(64)
        )
    };
    fs::write(set.join("meta.toml"), meta("gki")).unwrap();
    let vendor_dir = vendor.to_str().unwrap();
    let cases = [
        (
            "pf-replace",
            "gki",
            "E-REPLACE-STOCK",
            "r/manifest.toml: stock.replaces",
        ),
        (
            "pf-slot",
            "gki",
            "E-SLOT-STOCK",
            "s/manifest.toml: kmi.slots",
        ),
        (
            "pf-slot",
            "ogki",
            "E-FLAVOR",
            "boards/device/fixture/stock/1.0.toml",
        ),
    ];
    for (profile, flavor, code, at) in cases {
        fs::write(set.join("meta.toml"), meta(flavor)).unwrap();
        for plan in [false, true] {
            let mut args = vec!["--runner", "host", "build", profile, "--no-qemu", "--json"];
            if plan {
                args.push("--plan");
            }
            args.extend(["--vendor-dir", vendor_dir]);
            let output = lunar_with_home(&root, &home, &args);
            let value = error_document(&output, code, 4);
            let error = &value["error"];
            assert_eq!(error["at"], at, "{output:?}");
            assert!(error["why"].as_str().is_some_and(|w| !w.is_empty()));
            assert!(error["hint"].as_str().is_some_and(|h| !h.is_empty()));
            assert_eq!(
                error["next"],
                serde_json::json!([format!("lunar build {profile} --plan")])
            );
        }
        // Nothing was fetched: no toolchain, source or cache directory.
        assert!(!home.join("cache").exists(), "{profile}: {code}");
        let human = lunar_with_home(
            &root,
            &home,
            &[
                "--runner",
                "host",
                "build",
                profile,
                "--no-qemu",
                "--vendor-dir",
                vendor_dir,
            ],
        );
        let stderr = String::from_utf8_lossy(&human.stderr);
        assert!(stderr.contains(&format!("error[{code}]: ")), "{stderr}");
        assert!(stderr.contains(&format!("\nat: {at}\nwhy: ")), "{stderr}");
        assert!(stderr.contains("\nhint: "), "{stderr}");
    }
    // A builtin replacement of a module the set has blocks it, which frees
    // its slot: the selection then passes the preflight.
    fs::write(set.join("meta.toml"), meta("gki")).unwrap();
    fs::write(
        vendor.join("r/manifest.toml"),
        "name = \"r\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[stock]\nreplaces = [\"zram\"]\n[preset]\nenable = true\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/pf-slot.toml"),
        "name = \"pf-slot\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\nfeatures = [{ name = \"s\", mode = \"builtin\" }, { name = \"r\", mode = \"builtin\" }]\n",
    )
    .unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "pf-slot",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor_dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["preflight"]["unchecked"], serde_json::json!([]));
    assert!(
        value["preflight"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["level"] != "error"),
        "{value}"
    );
    assert!(!home.join("cache").exists());
    // A module group of the device layer that lunar builds is planned
    // from the device layers alone, with its consumer: a builtin feature
    // with a blob directory, whose vendor's module-swap plugin (its
    // fixture) embeds the group.
    let dir = vendor.join("core/module_swap");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.toml"), "name = \"swap\"\nplugin = \"module-swap\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n").unwrap();
    fs::write(dir.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
    fs::write(
        dir.join("build.toml"),
        "object = [\n  { name = \"generated_blobs\", modinfo = \"none\", sources = [\"generated_blobs.S\"], when = \"enable\" },\n]\n\n[flags]\ngenerated = [\"blobs/\", \"generated_blobs.S\"]\nkbuild_extra = \"AFLAGS_generated_blobs.o := -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs\"\n",
    )
    .unwrap();
    copy_dir(
        &workspace().join("tests/fixtures/embed/module-swap"),
        &vendor.join("plugins/module-swap"),
    );
    let manifest = fs::read_to_string(vendor.join("vendor.toml")).unwrap();
    fs::write(
        vendor.join("vendor.toml"),
        manifest.replace(
            "plugins = [\"plugins/module-blocklist\"]",
            "plugins = [\"plugins/module-blocklist\", \"plugins/module-swap\"]",
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join("boards/device/grouped/stock")).unwrap();
    fs::write(
        root.join("boards/device/grouped/device.toml"),
        "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\nmodule_groups = { \"g/wlan\" = {} }\n",
    )
    .unwrap();
    fs::write(
        root.join("boards/device/grouped/stock/1.0.toml"),
        "os = \"os1\"\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/pf-groups.toml"),
        "name = \"pf-groups\"\nsource = \"android16-6.12\"\ndevice = \"grouped\"\nstock = \"1.0\"\nfeatures = []\n",
    )
    .unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "pf-groups",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor_dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(
        value["module_groups"],
        serde_json::json!(["g/wlan"]),
        "{value}"
    );
    // The plugin's plan hook selected the consumer; its embed plugin runs.
    assert!(
        value["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "core/module_swap" || f == "core/module_swap"),
        "{value}"
    );
    assert_eq!(
        value["embed_hooks"],
        serde_json::json!(["module-swap"]),
        "{value}"
    );
    // The plan reads no module set (grouped-1.0 is not installed) and
    // clones no source.
    assert!(!home.join("modules/grouped-1.0").exists());
    assert!(!home.join("cache").exists());
    // Without features, the plan still says which checks did not run.
    fs::write(
        root.join("profiles/pf-bare.toml"),
        "name = \"pf-bare\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\n",
    )
    .unwrap();
    fs::remove_dir_all(&set).unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "pf-bare",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor_dir,
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let unchecked = json(&output)["preflight"]["unchecked"].clone();
    assert!(
        unchecked.as_array().is_some_and(|u| u.len() == 1
            && u[0]
                .as_str()
                .unwrap()
                .starts_with("stock module checks not done")),
        "{unchecked}"
    );
}

/// The plan of a 6.1 device whose source repository group lunar builds
/// (aurora's WLAN group: a `lunar.lock` row with `builder = "lunar"`)
/// needs neither its module sets nor a clone of the source repository.
#[test]
fn build_plan_of_a_source_repository_group_reads_no_set_and_clones_nothing() {
    let root = copied_project("plan-source-group-project");
    let vendor = tmp("plan-source-group-vendor");
    let home = tmp("plan-source-group-home");
    let _ = fs::remove_dir_all(&vendor);
    let _ = fs::remove_dir_all(&home);
    // The fixture's lock: groups/demo/wifi is lunar's on android14-6.1.
    fs::copy(
        fixture_project().join("lunar.lock"),
        root.join("lunar.lock"),
    )
    .unwrap();
    let lock = fs::read_to_string(root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains("builder = \"lunar\",\n    commit = \"245bc430dfcd348a8bccc7aedb50e2b881f39219\",\n    from = \"vendor:qcom\",\n    id = \"groups/demo/wifi\""),
        "{lock}"
    );
    for dir in ["core/blocklist", "plugins/module-blocklist"] {
        copy_dir(
            &workspace().join("tests/fixtures/vendor-v2").join(dir),
            &vendor.join(dir),
        );
    }
    copy_dir(
        &workspace().join("tests/fixtures/embed/module-swap"),
        &vendor.join("plugins/module-swap"),
    );
    fs::write(
        vendor.join("vendor.toml"),
        fs::read_to_string(workspace().join("tests/fixtures/vendor-v2/vendor.toml"))
            .unwrap()
            .replace(
                "plugins = [\"plugins/module-blocklist\"]",
                "plugins = [\"plugins/module-blocklist\", \"plugins/module-swap\"]",
            ),
    )
    .unwrap();
    let swap = vendor.join("core/module_swap");
    fs::create_dir_all(&swap).unwrap();
    fs::write(swap.join("manifest.toml"), "name = \"swap\"\nplugin = \"module-swap\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n").unwrap();
    fs::write(swap.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
    fs::write(swap.join("config.toml"), "[enable]\n").unwrap();
    fs::write(
        swap.join("build.toml"),
        "object = [\n  { name = \"generated_blobs\", modinfo = \"none\", sources = [\"generated_blobs.S\"], when = \"enable\" },\n]\n\n[flags]\ngenerated = [\"blobs/\", \"generated_blobs.S\"]\nkbuild_extra = \"AFLAGS_generated_blobs.o := -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs\"\n",
    )
    .unwrap();
    if !bwrap_or_skip("build_plan_of_a_source_repository_group_reads_no_set_and_clones_nothing") {
        return;
    }
    for dir in [
        "boards/soc/v",
        "boards/oem/fixture/os",
        "boards/device/aurora-like/stock",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("boards/soc/v/fixture.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/oem.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/os/os1.toml"), "").unwrap();
    fs::write(
        root.join("boards/device/aurora-like/device.toml"),
        "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android14-6.1\"]\nstatus = \"supported\"\nmodule_groups = { \"groups/demo/wifi\" = {} }\n",
    )
    .unwrap();
    fs::write(
        root.join("boards/device/aurora-like/stock/OS3.0.305.0.WNACNXM.toml"),
        "os = \"os1\"\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/pf-aurora.toml"),
        "name = \"pf-aurora\"\nsource = \"android14-6.1\"\ndevice = \"aurora-like\"\nstock = \"OS3.0.305.0.WNACNXM\"\nfeatures = []\n",
    )
    .unwrap();
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "pf-aurora",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(
        value["module_groups"],
        serde_json::json!(["groups/demo/wifi"]),
        "{value}"
    );
    assert_eq!(
        value["embed_hooks"],
        serde_json::json!(["module-swap"]),
        "{value}"
    );
    // No module set was read (none is installed) and nothing was cloned or
    // fetched: not the source repository, not the kernel, not an external.
    assert!(!home.join("modules").exists());
    assert!(!home.join("cache").exists());
    assert!(!root.join("../absent/src-qcom").exists());
}

/// `lunar` with git's URL rewriting of `url` to the local repository
/// `local`, as an `insteadOf` in the git configuration does.
fn lunar_rewriting(root: &Path, home: &Path, url: &str, local: &Path, args: &[&str]) -> Output {
    lunar_command(root, home, args)
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}.insteadOf", local.display()),
        )
        .env("GIT_CONFIG_VALUE_0", url)
        .output()
        .unwrap()
}

/// Device data repositories: trust, lock, fetch and show, the stock status
/// of the preflight for each case, and the qemu_skip entries a data
/// repository owns.
#[test]
fn device_data_repositories_decide_the_stock_status() {
    const URL: &str = "https://devices.invalid/org/data";
    let base = tmp("devices-cli");
    let _ = fs::remove_dir_all(&base);
    let root = copied_project("devices-cli/project");
    let home = base.join("home");
    let vendor = base.join("vendor");
    fs::create_dir_all(&vendor).unwrap();
    for dir in [
        "boards/soc/v",
        "boards/oem/fixture/os",
        "boards/device/fixture/stock",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("boards/soc/v/fixture.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/oem.toml"), "").unwrap();
    fs::write(root.join("boards/oem/fixture/os/os1.toml"), "").unwrap();
    fs::write(
        root.join("boards/device/fixture/device.toml"),
        "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android16-6.12\"]\nstatus = \"planned\"\n",
    )
    .unwrap();
    fs::write(
        root.join("boards/device/fixture/stock/1.0.toml"),
        "os = \"os1\"\n",
    )
    .unwrap();
    fs::write(
        root.join("profiles/pf-data.toml"),
        "name = \"pf-data\"\nsource = \"android16-6.12\"\ndevice = \"fixture\"\nstock = \"1.0\"\n",
    )
    .unwrap();
    let meta = |hash: &str| {
        format!(
            "name = \"fixture-1.0\"\nflavor = \"gki\"\nkmi = \"android16-6.12:6\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\n\n[partitions.vendor_dlkm]\nmodules = 1\nload_lines = 1\n[partitions.vendor_dlkm.module_sha256]\n\"zram.ko\" = \"{hash}\"\n[partitions.vendor_dlkm.list_sha256]\n"
        )
    };
    let set = home.join("modules/fixture-1.0");
    let install = |hash: &str| {
        fs::create_dir_all(set.join("vendor_dlkm")).unwrap();
        fs::write(set.join("vendor_dlkm/modules.load"), "zram.ko\n").unwrap();
        fs::write(set.join("meta.toml"), meta(hash)).unwrap();
    };
    let vendor_dir = vendor.to_str().unwrap();
    let local = base.join("data");
    let stock = |rewrite: bool| {
        let args = [
            "build",
            "pf-data",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor_dir,
        ];
        let output = if rewrite {
            lunar_rewriting(&root, &home, URL, &local, &args)
        } else {
            lunar_with_home(&root, &home, &args)
        };
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let value = json(&output);
        let stock = value["preflight"]["stock"].clone();
        let unchecked = value["preflight"]["unchecked"].clone();
        if stock["status"] == "unchecked" {
            assert_eq!(
                unchecked[0],
                format!(
                    "stock module checks not done: {}",
                    stock["reason"].as_str().unwrap()
                ),
                "{value}"
            );
        }
        stock
    };
    let hash = "1".repeat(64);

    // Without devices: a module set installed by hand is local, and the
    // checks run.
    install(&hash);
    assert_eq!(
        stock(false),
        serde_json::json!({ "status": "local", "set": "fixture-1.0", "reason": "local module set, not locked" })
    );
    fs::remove_dir_all(&set).unwrap();
    let missing = stock(false);
    assert_eq!(missing["status"], "unchecked");
    assert!(
        missing["reason"]
            .as_str()
            .unwrap()
            .starts_with("no device data is configured"),
        "{missing}"
    );

    // A data repository with the module set.
    fs::create_dir_all(local.join("gki/fixture-1.0")).unwrap();
    fs::write(
        local.join("devices.toml"),
        "schema = 1\nname = \"test data\"\nvisibility = \"private\"\n",
    )
    .unwrap();
    fs::write(
        local.join("gki/fixture-1.0/meta.toml"),
        format!(
            "qemu_skip = [{{ module = \"zram\", reason = \"needs hardware\", reviewed = \"2026-11-21\" }}]\n{}",
            meta(&hash)
        ),
    )
    .unwrap();
    fs::write(
        local.join("gki/fixture-1.0/release.toml"),
        format!(
            "file = \"fixture-1.0.tar.gz\"\nsha256 = \"{}\"\nsize = 10\ntag = \"modules-fixture-1.0\"\nurl = \"https://127.0.0.1:9/fixture-1.0.tar.gz\"\n",
            "0".repeat(64)
        ),
    )
    .unwrap();
    git(&local, &["init", "-q", "-b", "main"]);
    git(&local, &["add", "-A"]);
    git(&local, &["commit", "-q", "-m", "data"]);
    let commit = git(&local, &["rev-parse", "main"]);
    let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
    fs::write(
        root.join("lunar.toml"),
        format!("devices = [{{ url = \"{URL}\", ref = \"main\" }}]\n{text}"),
    )
    .unwrap();

    // lunar.toml's devices need trust before anything else.
    let output = lunar_rewriting(&root, &home, URL, &local, &["devices", "lock", "--json"]);
    let value = error_document(&output, "trust.unconfirmed", 4);
    assert_eq!(
        value["error"]["at"],
        "lunar.toml: devices devices.invalid/org/data"
    );
    let output = lunar_with_home(&root, &home, &["trust", "add", URL, "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let not_locked = stock(false);
    assert!(
        not_locked["reason"]
            .as_str()
            .unwrap()
            .contains("is not locked; run `lunar devices lock`"),
        "{not_locked}"
    );
    let output = lunar_rewriting(&root, &home, URL, &local, &["devices", "lock", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json(&output)["repositories"][0]["commit"], commit.as_str());
    let lock = fs::read_to_string(root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "devices = [\n  {{\n    commit = \"{commit}\",\n    from = \"project\",\n    ref = \"main\",\n    url = \"{URL}\",\n  }},\n]\n"
        )),
        "{lock}"
    );
    let not_fetched = stock(false);
    assert!(
        not_fetched["reason"]
            .as_str()
            .unwrap()
            .contains("is not fetched at its locked commit"),
        "{not_fetched}"
    );

    // fetch: the repository, then the module set, whose download fails
    // without stopping the command.
    let output = lunar_command(&root, &home, &["devices", "fetch", "--json"])
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}.insteadOf", local.display()),
        )
        .env("GIT_CONFIG_VALUE_0", URL)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["repos"][0]["commit"], commit.as_str());
    assert_eq!(value["repos"][0]["network"], true);
    // Every module set of every device without --profile.
    let sets = value["sets"].as_array().unwrap();
    let fixture = sets
        .iter()
        .find(|s| s["module_set"] == "fixture-1.0")
        .unwrap();
    assert_eq!(fixture["action"], "failed");
    assert!(sets.len() > 1, "{value}");
    assert!(
        sets.iter()
            .filter(|s| s["module_set"] != "fixture-1.0")
            .all(|s| s["action"] == "missing" || s["action"] == "local"),
        "{value}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("warning: module set fixture-1.0:"),
        "{output:?}"
    );
    let not_installed = stock(false);
    assert_eq!(not_installed["url"], URL);
    assert_eq!(not_installed["commit"], commit.as_str());
    // The failed download is remembered for the build.
    let reason = not_installed["reason"].as_str().unwrap();
    assert!(
        reason.contains("is not installed; its last download failed: ")
            && reason.contains("https://127.0.0.1:9/fixture-1.0.tar.gz")
            && reason.ends_with("; run `lunar devices fetch --profile pf-data`"),
        "{not_installed}"
    );
    // A fetched module set that is not installed still belongs to its data
    // repository: its qemu_skip entries are listed from there, and edits
    // name the file there.
    let value = json(&lunar_with_home(
        &root,
        &home,
        &["modules", "qemu-skip", "fixture-1.0", "list", "--json"],
    ));
    assert_eq!(value["qemu_skip"][0]["module"], "zram");
    assert_eq!(
        value["from"],
        "devices.invalid/org/data: gki/fixture-1.0/meta.toml"
    );
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "modules",
            "qemu-skip",
            "fixture-1.0",
            "remove",
            "zram",
            "--json",
        ],
    );
    error_document(&output, "moduleset.data_repo", 4);

    // Installed and matching: checked.
    install(&hash);
    assert_eq!(
        stock(false),
        serde_json::json!({ "status": "checked", "set": "fixture-1.0", "url": URL, "commit": commit })
    );
    // Without its load lists the checks run only in part, and say so.
    fs::remove_file(set.join("vendor_dlkm/modules.load")).unwrap();
    let partial = stock(false);
    assert_eq!(partial["status"], "partial", "{partial}");
    assert_eq!(partial["url"], URL);
    assert!(
        partial["reason"]
            .as_str()
            .unwrap()
            .contains("the stock modules that load are unknown"),
        "{partial}"
    );
    install(&hash);
    let output = lunar_with_home(
        &root,
        &home,
        &["devices", "fetch", "--profile", "pf-data", "--json"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["repos"][0]["network"], false);
    assert_eq!(value["sets"][0]["action"], "up_to_date");
    let value = json(&lunar_with_home(
        &root,
        &home,
        &["devices", "show", "--json"],
    ));
    let value = &value["repositories"];
    assert_eq!(value[0]["fetched"], true);
    assert_eq!(value[0]["name"], "test data");
    assert_eq!(value[0]["sets"][0]["state"], "matches");

    // The data repository owns the qemu_skip entries of its module set.
    let value = json(&lunar_with_home(
        &root,
        &home,
        &["modules", "qemu-skip", "fixture-1.0", "list", "--json"],
    ));
    assert_eq!(value["qemu_skip"][0]["reviewed"], "2026-11-21");
    assert_eq!(
        value["from"],
        "devices.invalid/org/data: gki/fixture-1.0/meta.toml"
    );
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "modules",
            "qemu-skip",
            "fixture-1.0",
            "add",
            "x",
            "--reason",
            "r",
            "--json",
        ],
    );
    let value = error_document(&output, "moduleset.data_repo", 4);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gki/fixture-1.0/meta.toml"),
        "{value}"
    );

    // An installed copy that differs is not checked.
    install(&"2".repeat(64));
    let differs = stock(false);
    assert_eq!(differs["status"], "unchecked");
    assert!(
        differs["reason"]
            .as_str()
            .unwrap()
            .contains("installed but differs"),
        "{differs}"
    );
    let text = stdout(&lunar_with_home(
        &root,
        &home,
        &["build", "pf-data", "--plan", "--vendor-dir", vendor_dir],
    ));
    assert!(
        text.contains("stock modules\n  unchecked: module set fixture-1.0"),
        "{text}"
    );

    // The release line comes from the locked meta.toml: an installed copy
    // with the same modules that says ogki does not make a gki build fail.
    fs::write(
        set.join("meta.toml"),
        meta(&hash).replace("flavor = \"gki\"", "flavor = \"ogki\""),
    )
    .unwrap();
    assert_eq!(stock(false)["status"], "checked");
    // A data repository that says ogki fails a gki build, though the
    // module set is not installed.
    fs::remove_dir_all(&set).unwrap();
    fs::create_dir_all(local.join("ogki")).unwrap();
    git(&local, &["mv", "gki/fixture-1.0", "ogki/fixture-1.0"]);
    let moved = fs::read_to_string(local.join("ogki/fixture-1.0/meta.toml"))
        .unwrap()
        .replace("flavor = \"gki\"", "flavor = \"ogki\"");
    fs::write(local.join("ogki/fixture-1.0/meta.toml"), moved).unwrap();
    git(&local, &["commit", "-q", "-am", "ogki"]);
    for args in [
        &["devices", "lock"][..],
        &["devices", "fetch", "--profile", "pf-data"][..],
    ] {
        let output = lunar_command(&root, &home, args)
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", local.display()),
            )
            .env("GIT_CONFIG_VALUE_0", URL)
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
    let output = lunar_with_home(
        &root,
        &home,
        &[
            "build",
            "pf-data",
            "--plan",
            "--json",
            "--vendor-dir",
            vendor_dir,
        ],
    );
    let value = error_document(&output, "E-FLAVOR", 4);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("the source is gki and the stock module set fixture-1.0 is ogki"),
        "{value}"
    );
}

fn command_error_golden(output: &Output, code: &str, at: &str, masks: &[(&Path, &str)]) {
    let value = error_document(output, code, 1);
    assert_eq!(value["error"]["at"], at);
    assert!(!value["error"]["hint"].as_str().unwrap().is_empty());
    assert!(!value["error"]["next"].as_array().unwrap().is_empty());
    golden(
        &format!("json/error-{}.json", code.replace('.', "-")),
        &masked(&stdout(output), masks),
    );
}

/// Compares `actual` with `crates/cli/tests/golden/<name>`; with `LUNAR_BLESS=1` writes it
/// instead. Paths of the test and long hex commits are replaced first (`masked`).
fn golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("LUNAR_BLESS").is_some_and(|v| v == "1") {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        expected == actual,
        "{name} differs from {} (LUNAR_BLESS=1 cargo test rewrites it):\n{actual}",
        path.display()
    );
}

/// `text` with each of `paths` replaced by its placeholder, today's date by `<today>`, and
/// the words that change with each commit or week: 40-digit commits (`<commit>`), the build
/// repository's commit in a release name (`g<sha>`) and the week (`<week>`, as in `26w49a`).
fn masked(text: &str, paths: &[(&Path, &str)]) -> String {
    let mut text = text.to_string();
    for (path, name) in paths {
        text = text.replace(path.to_str().unwrap(), name);
    }
    let today = Command::new("date").arg("-u").arg("+%Y-%m-%d").output();
    let today = String::from_utf8(today.unwrap().stdout).unwrap();
    text = text.replace(today.trim(), "<today>");
    let hex = |w: &str| w.chars().all(|c| c.is_ascii_hexdigit());
    let mut out = String::new();
    let mut word = String::new();
    for c in text.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_alphanumeric() {
            word.push(c);
            continue;
        }
        let b = word.as_bytes();
        let week = b.len() >= 5
            && b[..2].iter().all(u8::is_ascii_digit)
            && b[2] == b'w'
            && b[3..5].iter().all(u8::is_ascii_digit)
            && b[5..].iter().all(u8::is_ascii_lowercase);
        if word.len() == 40 && hex(&word) {
            out.push_str("<commit>");
        } else if word.len() > 7 && word.starts_with('g') && hex(&word[1..]) && out.ends_with('-') {
            out.push_str("g<sha>");
        } else if week {
            out.push_str("<week>");
        } else {
            out.push_str(&word);
        }
        word.clear();
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

/// Every JSON document that the fixture project gives without the network: its golden
/// file shows the fields in their order, with `schema_version` first.
#[test]
fn json_documents_match_their_goldens() {
    let home = tmp("golden-home");
    let _ = fs::remove_dir_all(&home);
    let project = fixture_project();
    let workspace = workspace();
    let paths = [
        (project.as_path(), "<project>"),
        (home.as_path(), "<home>"),
        (workspace.as_path(), "<workspace>"),
    ];
    for (name, args) in [
        ("sources-list", &["sources", "list"][..]),
        ("toolchain-list", &["toolchain", "list"]),
        ("config-show-resolved", &["config", "show", "--resolved"]),
        ("trust-list", &["trust", "list"]),
        ("device-list", &["device", "list"]),
        ("profile-list", &["profile", "list"]),
        ("profile-show", &["profile", "show", "gki-android14-6.1"]),
        ("plugin-list", &["plugin", "list"]),
        ("devices-show", &["devices", "show"]),
        ("external-show", &["external", "show"]),
        ("tool-list", &["tool", "list"]),
        ("modules-list", &["modules", "list"]),
    ] {
        let args = [&["--json"][..], args].concat();
        let output = lunar_with_home(&project, &home, &args);
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        let text = stdout(&output);
        assert!(
            text.starts_with("{\n  \"schema_version\": 1,"),
            "{name}: {text}"
        );
        let text = if name == "vendor-show" {
            text.replace("\"dirty\": true", "\"dirty\": false")
        } else {
            text
        };
        golden(&format!("json/{name}.json"), &masked(&text, &paths));
    }
    // `vendor show` reads the vendor's local clone, which the fixture names next to the build
    // repository. A copy of the project reads a vendor repository of the test's own instead,
    // with one member, so the document is the same wherever the test runs.
    let base = tmp("golden-vendor-show");
    let _ = fs::remove_dir_all(&base);
    let copy = base.join("project");
    copy_dir(&project, &copy);
    let text = fs::read_to_string(copy.join("lunar.toml")).unwrap();
    fs::write(
        copy.join("lunar.toml"),
        text.replace("../../../../lunarkernel_vendor_oss", "../vendor-repo"),
    )
    .unwrap();
    let repo = base.join("vendor-repo");
    fs::create_dir_all(repo.join("oems/acme")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test vendor\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"oems/acme\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("oems/acme/vendor.toml"),
        "schema = 1\nid = \"lunar-acme\"\nname = \"Acme features\"\nnamespace = \"oems/acme\"\nvisibility = \"private\"\nbranches = [\"android14-6.1\", \"android16-6.12\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    // SHA-1 commits, the 40 hex digits that `masked` replaces.
    git(&repo, &["init", "-q", "-b", "main", "--object-format=sha1"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let output = lunar_with_home(&copy, &home, &["--json", "vendor", "show"]);
    assert_eq!(output.status.code(), Some(0), "vendor-show: {output:?}");
    let paths = [
        (copy.as_path(), "<project>"),
        (repo.as_path(), "<vendor>"),
        (home.as_path(), "<home>"),
    ];
    golden("json/vendor-show.json", &masked(&stdout(&output), &paths));

    let (root, vendor, home) = two_vendor_case("golden-plan");
    let paths = [
        (root.as_path(), "<project>"),
        (vendor.as_path(), "<vendor>"),
        (home.as_path(), "<home>"),
    ];
    let dir = vendor.to_str().unwrap();
    for (name, args) in [
        ("build-plan", &["build", "two-a", "--plan"][..]),
        ("explain", &["explain", "core/a"]),
        ("vendor-check", &["vendor", "check"]),
    ] {
        let args = [&["--json"][..], args, &["--vendor-dir", dir]].concat();
        let output = lunar_with_home(&root, &home, &args);
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        golden(
            &format!("json/{name}.json"),
            &masked(&stdout(&output), &paths),
        );
    }
}

/// Under CI the progress on a terminal has no color with `--color=auto`; without CI the same
/// terminal gets color, which shows that the terminal is one.
#[test]
fn progress_under_ci_has_no_color_on_a_terminal() {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipped: no script(1) for a terminal");
        return;
    }
    let (root, vendor, home) = two_vendor_case("ci-terminal");
    let dir = vendor.to_str().unwrap();
    let lunar = lunar_command(
        &root,
        &home,
        &["-v", "build", "two-a", "--plan", "--vendor-dir", dir],
    );
    let mut line = vec![lunar.get_program().to_string_lossy().into_owned()];
    line.extend(lunar.get_args().map(|a| a.to_string_lossy().into_owned()));
    let quoted: Vec<String> = line
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
        .collect();
    // Only stderr goes to the terminal.
    let shell = format!("{} >/dev/null", quoted.join(" "));
    for ci in [None, Some("1")] {
        let mut command = Command::new("timeout");
        command
            .args(["60", "script", "-qec", &shell, "/dev/null"])
            .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .env_remove("LUNAR_HOME")
            .env_remove("CI")
            .env_remove("NO_COLOR")
            .env_remove("LUNAR_WARN")
            .env_remove("LUNAR_ALLOW")
            .env_remove("LUNAR_DELEGATED")
            .stdin(std::process::Stdio::null());
        if let Some(ci) = ci {
            command.env("CI", ci);
        }
        let output = command.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        // The commands of -v, colored or not.
        assert!(text.contains(" git -C "), "CI={ci:?}: {text}");
        assert_eq!(text.contains('\u{1b}'), ci.is_none(), "CI={ci:?}: {text:?}");
    }
}

/// The text of a plan, of `explain` with its derived values and of a finding that quotes
/// its line, with and without color; stderr of a pipe or of CI has no escape and no `\r`.
#[test]
fn text_output_matches_its_snapshots() {
    let (root, vendor, home) = two_vendor_case("snapshot");
    let paths = [
        (root.as_path(), "<project>"),
        (vendor.as_path(), "<vendor>"),
        (home.as_path(), "<home>"),
    ];
    let dir = vendor.to_str().unwrap();
    for (name, args) in [
        ("build-plan.txt", &["build", "two-a", "--plan"][..]),
        ("explain.txt", &["explain", "core/a"]),
    ] {
        let args = [args, &["--vendor-dir", dir]].concat();
        let output = lunar_with_home(&root, &home, &args);
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        golden(&format!("text/{name}"), &masked(&stdout(&output), &paths));
    }

    let manifest = vendor.join("core/a/manifest.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{text}colour = \"blue\"\n")).unwrap();
    for (name, color) in [
        ("vendor-check.txt", "never"),
        ("vendor-check.color.txt", "always"),
    ] {
        let args = ["--color", color, "vendor", "check", "--vendor-dir", dir];
        let output = lunar_with_home(&root, &home, &args);
        assert_eq!(output.status.code(), Some(4), "{name}: {output:?}");
        golden(&format!("text/{name}"), &masked(&stdout(&output), &paths));
    }
    fs::write(&manifest, text).unwrap();

    for ci in [None, Some("1")] {
        for args in [
            &["build", "two-a", "--plan", "--vendor-dir", dir][..],
            &["vendor", "check", "--vendor-dir", dir],
            &["-v", "build", "two-a", "--plan", "--vendor-dir", dir],
        ] {
            let mut command = lunar_command(&root, &home, args);
            if let Some(ci) = ci {
                command.env("CI", ci);
            }
            let output = command.output().unwrap();
            assert!(
                !output.stderr.contains(&b'\r') && !output.stderr.contains(&0x1b),
                "{args:?} CI={ci:?}: {output:?}"
            );
            // The check means something only when there is progress to check.
            if args[0] == "-v" {
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("$ git"),
                    "{args:?} CI={ci:?}: {output:?}"
                );
            }
        }
    }
}

/// The fixture's `text` of lunar.toml with only the lunar vendor: the
/// source repository vendors need local clones that the tests do not have.
fn lunar_vendor_only(text: &str) -> String {
    let start = text.find("\n\n  {\n    id = \"oplus\"").unwrap();
    let end = start + text[start..].find("\n]\n").unwrap();
    format!("{}{}", &text[..start], &text[end..])
}
