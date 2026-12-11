mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use lunar_core::build::index::VendorIndex;
use lunar_core::build::manifest::{self, CheckOptions, KernelCheck};
use lunar_core::build::problem::Problem;
use lunar_core::build::vendor::VendorInput;
use lunar_core::build::{explain, feature, kconfig, levels, relations, vendor};
use lunar_core::config::lock::Lock;
use lunar_core::config::trust::Trust;
use lunar_core::config::{FeatureMode, FeatureRef, Profile, Project};
use lunar_core::infra::home::Home;
use lunar_core::plugin;
use lunar_core::source::kconfig::KernelSymbols;
use serde_json::json;

const ACME: &str = "oems/acme";
const MISSING: &str = "vendor lunar-beta is not loaded (optional for vendor lunar-acme)";
const PROJECT: &str = "../../tests/fixtures/project";
const DEPS: &str = r#"requires = [
  "lunar",
  {
    id = "lunar-beta",
    namespace = "oems/beta",
    optional = true,
  },
  {
    id = "lunar-gamma",
    namespace = "oems/gamma",
    optional = true,
  },
]"#;

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn manifest(id: &str, ns: &str, extra: &str) -> String {
    format!(
        r#"schema = 1
id = {id:?}
name = {id:?}
namespace = {ns:?}
visibility = "public"
branches = ["*"]
{extra}

[license]
spdx = "GPL-2.0-only"
"#
    )
}

struct Case {
    repo: PathBuf,
    project: Project,
    home: Home,
}

/// The problems that `vendor::check` finds in the vendor tree of `case`
/// with the plugin installed: the same index, vendor graph and checks, with
/// the facts the plugin answered for the sources.
fn with_facts(case: &Case) -> Vec<Problem> {
    let mut index = VendorIndex::from_dir(&case.repo).unwrap();
    lunar_core::build::vendor_graph::report(&case.project, &case.home, &mut index).unwrap();
    support::attach(&case.repo, &mut index);
    let report = manifest::check(
        &index,
        None,
        &CheckOptions {
            generate_modinfo: case.project.config.general.generate_modinfo,
            kernel: KernelCheck::Unchecked("no --source given"),
            repo_wide: true,
            today: lunar_core::source::version::Date::today_utc(),
            review_after: None,
        },
    )
    .unwrap();
    report.problems
}

fn fixture(name: &str, beta: bool) -> Case {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("optional-vendor")
        .join(name);
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("vendor");
    let root = base.join("project");
    let members = if beta {
        "members = [\n  \"oems/acme\",\n  \"oems/beta\",\n]"
    } else {
        "members = [\"oems/acme\"]"
    };
    write(&repo, "vendor.toml", &manifest("lunar", "", members));
    write(
        &repo,
        "oems/acme/vendor.toml",
        &manifest("lunar-acme", ACME, DEPS),
    );
    if beta {
        write(
            &repo,
            "oems/beta/vendor.toml",
            &manifest("lunar-beta", "oems/beta", ""),
        );
    }
    write(
        &root,
        "lunar.toml",
        r#"vendor = [
  {
    id = "lunar",
    local = "../vendor",
    url = "https://git.example.com/vendor",
  },
]

[release]
name = "lunar"
gki = {
  package_prefix = "Lunar-GKI",
  public_repo = "example/lunar-gki",
}
ogki = {
  install_warning = "Install only on a matching device",
  package_prefix = "Lunar-OGKI",
  public_repo = "example/lunar-ogki",
}
"#,
    );
    let home = Home::new(base.join("home"));
    home.ensure().unwrap();
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(PROJECT)
            .join("toolchains.toml"),
        root.join("toolchains.toml"),
    )
    .unwrap();
    // The vendor `lunar` puts code into the kernel build, from this URL or,
    // for the tests that load the fixture project here, from the fixture's.
    let mut trust = Trust::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join(PROJECT)).unwrap();
    trust.add_features("git.example.com/vendor");
    trust.save(&root).unwrap();
    Case {
        repo,
        home,
        project: Project::load(&root).unwrap(),
    }
}

fn feat(root: &Path, id: &str, rel: &str, extra: &str) {
    write(
        root,
        &format!("{id}/manifest.toml"),
        &format!(
            r#"name = {id:?}

[license]
spdx = "GPL-2.0-only"

[origin]
kind = "original"

[support]
modes = [
  "builtin",
  "module",
]
branches = ["*"]

[preset]
enable = true

[relations]
{rel}
{extra}
"#
        ),
    );
    write(root, &format!("{id}/config.toml"), "[enable]\n");
    write(root, &format!("{id}/build.toml"), "");
    write(
        root,
        &format!("{id}/README.md"),
        "# Fixture\n\nA fixture.\n",
    );
}

fn contributor(root: &Path) {
    feat(root, "oems/acme/part", "", "");
    write(
        root,
        "oems/acme/part/build.toml",
        r#"contribute = [
  {
    host = "oems/beta/host",
    object = "host",
    sources = ["part.c"],
    when = "enable",
  },
]
"#,
    );
    write(
        root,
        "oems/acme/part/part.c",
        "// SPDX-License-Identifier: GPL-2.0-only\n",
    );
    let file = "oems/acme/part/manifest.toml";
    let text = fs::read_to_string(root.join(file)).unwrap();
    write(root, file, &text.replace("enable = true", "enable = false"));
}

fn notes(report: &vendor::VendorCheck) -> Vec<&str> {
    report
        .problems()
        .filter(|p| p.code == "N-OFF")
        .map(|p| p.message.as_str())
        .collect()
}

fn checked(case: &Case, ids: &[&str]) -> vendor::VendorCheck {
    vendor::check(
        &case.project,
        &case.home,
        &case.repo,
        &ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        None,
    )
    .unwrap()
}

#[test]
fn absent_targets_are_reported_without_static_relation_errors() {
    let case = fixture("notes", false);
    feat(&case.repo, "rust/lunar", "", "");
    feat(&case.repo, "core/probe", "requires = [\"rust/lunar\"]", "");
    feat(
        &case.repo,
        "oems/acme/a",
        "requires = [\"oems/acme/b\"]",
        "",
    );
    feat(
        &case.repo,
        "oems/acme/b",
        r#"requires = ["oems/beta/x"]
corequires = [
  "oems/acme/c",
  "oems/gamma/y",
]
optional = ["oems/beta/stray"]
after = ["oems/gamma/order"]
conflicts = ["oems/beta/conflict"]
"#,
        "\n[stock]\nreplaces = [\"stock_b\"]",
    );
    feat(
        &case.repo,
        "oems/acme/c",
        "corequires = [\"oems/acme/b\"]",
        "",
    );
    contributor(&case.repo);
    write(
        &case.repo,
        "oems/acme/b/imports.rs",
        r#"// SPDX-License-Identifier: GPL-2.0-only
lunar::import! {
    from: "oems/beta/x",
    fn beta_read() -> i32;
}
"#,
    );
    let full = checked(&case, &[]);
    let bad: Vec<_> = full
        .problems()
        .filter(|p| matches!(p.code, "E-REL" | "E-OEM-LEAK" | "E-RUST" | "W-RUST-XFEAT"))
        .collect();
    assert!(bad.is_empty(), "{bad:?}");
    let hard = "feature oems/acme/b cannot be enabled: it needs oems/beta/x (vendor lunar-beta), oems/gamma/y (vendor lunar-gamma), which are not loaded (optional for vendor lunar-acme)";
    let soft = "feature oems/acme/b: oems/beta/stray (vendor lunar-beta) is left out in the built-in form; the module form cannot be enabled; oems/gamma/order (vendor lunar-gamma) orders nothing; oems/beta/conflict (vendor lunar-beta) never conflicts";
    let via = |id: &str| {
        format!(
            "feature oems/acme/{id} may not be enabled: oems/acme/{id} -> oems/acme/b -> oems/beta/x (vendor lunar-beta is not loaded); a stock module that oems/acme/b replaces can stand in for it in the module form"
        )
    };
    let mut expected = vec![via("a"), hard.into(), soft.into(), via("c"), "feature oems/acme/part cannot be selected: it contributes to oems/beta/host (vendor lunar-beta), which is not loaded (optional for vendor lunar-acme)".into()];
    for vendor in ["lunar-beta", "lunar-gamma"] {
        expected.push(format!("vendor lunar-acme: optional vendor {vendor} is not loaded: relations to its features count as never active, and references to its Kconfig symbols, headers and Rust exports are checked only in a project that loads it"));
    }
    expected.sort();
    let mut actual = notes(&full);
    actual.sort_unstable();
    assert_eq!(actual, expected);
    let selected = checked(&case, &["oems/acme/b"]);
    assert_eq!(notes(&selected), [hard, soft]);
    let explain = || {
        explain::explain(
            &case.project,
            &case.home,
            &explain::Request {
                subject: "oems/acme/b",
                kind: None,
                profile: None,
                input: &VendorInput::dir(case.repo.clone()),
            },
        )
        .unwrap()
    };
    assert_eq!(
        serde_json::to_value(explain()).unwrap()["definition"]["off"],
        json!([hard, soft])
    );
    let hidden = levels::Levels::default()
        .with_cli(&[], &["N-OFF".into()])
        .unwrap();
    levels::scoped(hidden, || {
        assert!(notes(&checked(&case, &[])).is_empty());
        assert!(
            serde_json::to_value(explain()).unwrap()["definition"]
                .get("off")
                .is_none()
        );
    });
}

#[test]
fn absent_vendor_symbols_and_imports_keep_their_own_checks() {
    let case = fixture("symbols", false);
    // Without "lunar" in requires, the root prefix LUNAR_ must not claim
    // the symbols of the absent vendor.
    write(
        &case.repo,
        "oems/acme/vendor.toml",
        &manifest("lunar-acme", ACME, &DEPS.replace("  \"lunar\",\n", "")),
    );
    feat(
        &case.repo,
        "oems/acme/guard",
        "requires = [\"oems/beta/x\"]\noptional = [\n  \"oems/beta/s\",\n  \"oems/beta/s\",\n]",
        "",
    );
    write(
        &case.repo,
        "oems/acme/guard/config.toml",
        r#"[enable]
depends = {
  all = ["LUNAR_BETA_STRAY"],
}
select = {
  suggest = ["LUNAR_BETA_PICK"],
}

[extra]
type = "bool"
"#,
    );
    write(
        &case.repo,
        "oems/acme/guard/guard.c",
        "// SPDX-License-Identifier: GPL-2.0-only\n#if IS_ENABLED(CONFIG_LUNAR_BETA_STRAY)\n#endif\n",
    );
    write(
        &case.repo,
        "oems/acme/guard/imports.rs",
        r#"// SPDX-License-Identifier: GPL-2.0-only
lunar::import! {
    from: "oems/beta/x",
    fn beta_symbol_get_probe() -> i32;
}
lunar::import! {
    from: "oems/beta/unlisted",
    fn beta_read() -> i32;
}
"#,
    );
    feat(&case.repo, "core/probe", "", "");
    write(
        &case.repo,
        "core/probe/probe.c",
        "// SPDX-License-Identifier: GPL-2.0-only\n#if IS_ENABLED(CONFIG_LUNAR_BETA_STRAY)\n#endif\n",
    );
    // The kernel symbols make E-REF check every symbol that no loaded
    // feature defines.
    write(
        &case.repo.parent().unwrap().join("kernel"),
        "Kconfig",
        "config BLOCK\n\tbool \"BLOCK\"\n",
    );
    let kernel = vendor::KernelTree::Symbols(
        KernelSymbols::from_dir(&case.repo.parent().unwrap().join("kernel")).unwrap(),
    );
    let report = vendor::check(&case.project, &case.home, &case.repo, &[], Some(&kernel)).unwrap();
    let messages = |code| {
        report
            .problems()
            .filter(|p| p.code == code)
            .map(|p| format!("{} {}", p.file, p.message))
            .collect::<Vec<_>>()
    };
    // References to the symbols of the absent vendor wait for a project
    // that loads it, from vendors that declare it and from others alike.
    for code in ["E-OEM-LEAK", "E-RUST", "E-REF"] {
        assert!(messages(code).is_empty(), "{:?}", messages(code));
    }
    // The import from oems/beta/unlisted is required by derivation, so only
    // the symbol_get declaration is left to warn about. The Rust checks
    // judge the plugin's facts, which the check reads with the plugin
    // installed.
    let rust = with_facts(&case);
    let rust_messages = |code| {
        rust.iter()
            .filter(|p| p.code == code)
            .map(|p| format!("{} {}", p.file, p.message))
            .collect::<Vec<_>>()
    };
    assert!(
        rust_messages("E-RUST").is_empty(),
        "{:?}",
        rust_messages("E-RUST")
    );
    let xfeat = rust_messages("W-RUST-XFEAT");
    assert_eq!(xfeat.len(), 1, "{xfeat:?}");
    assert!(
        xfeat
            .iter()
            .any(|m| m.contains("declares beta_symbol_get_probe")),
        "{xfeat:?}"
    );
    let soft = notes(&report)
        .into_iter()
        .find(|m| m.starts_with("feature oems/acme/guard: "))
        .unwrap();
    assert_eq!(soft.matches("oems/beta/s ").count(), 1, "{soft}");
}

#[test]
fn unauthorized_and_unknown_targets_still_fail() {
    let case = fixture("bad-targets", false);
    feat(&case.repo, "core/probe", "requires = [\"oems/beta/z\"]", "");
    feat(
        &case.repo,
        "oems/acme/probe",
        "requires = [\"oems/acme/typo\"]",
        "",
    );
    let report = checked(&case, &[]);
    let has = |code, text| {
        report
            .problems()
            .any(|p| p.code == code && p.message.contains(text))
    };
    assert!(has("E-REL", "would belong to vendor lunar-beta"));
    assert!(has(
        "E-OEM-LEAK",
        "vendor lunar does not require vendor lunar-beta"
    ));
    assert!(has("E-REL", "oems/acme/typo is not a feature"));
    assert!(
        report
            .problems()
            .filter(|p| p.code == "N-OFF")
            .all(|p| p.feature.is_none())
    );
}

#[test]
fn render_ignores_stray_config_but_keeps_loaded_optional_kconfig() {
    for beta in [false, true] {
        let case = fixture(if beta { "loaded" } else { "absent" }, beta);
        feat(
            &case.repo,
            "oems/acme/probe",
            "optional = [\"oems/beta/stray\"]",
            "",
        );
        if beta {
            feat(&case.repo, "oems/beta/stray", "", "");
            feat(
                &case.repo,
                "oems/acme/typo",
                "requires = [\"oems/beta/typo\"]",
                "",
            );
            assert!(
                checked(&case, &["oems/acme/typo"])
                    .problems()
                    .any(|p| p.code == "E-REL" && p.message.contains("not a feature"))
            );
        } else {
            write(&case.repo, "oems/beta/stray/config.toml", "[enable]\n");
        }
        let rendered = vendor::render(
            &case.project,
            &case.home,
            &case.repo,
            "oems/acme/probe",
            false,
            &[],
        )
        .unwrap();
        assert_eq!(
            rendered
                .iter()
                .any(|f| f.text.contains("LUNAR_BETA_STRAY || !LUNAR_BETA_STRAY")),
            beta,
            "{rendered:?}"
        );
        if beta {
            write(
                &case.repo,
                "oems/acme/vendor.toml",
                &manifest("lunar-acme", ACME, &DEPS.replace("oems/beta", "oems/other")),
            );
            assert!(
                checked(&case, &[]).problems().any(
                    |p| p.code == "E-VENDOR-DEP" && p.message.contains("loaded with namespace")
                )
            );
        }
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn plugin_discovery_and_vendor_show_accept_absent_dependencies() {
    let case = fixture("plugins", false);
    write(
        &case.repo,
        "oems/acme/vendor.toml",
        &manifest(
            "lunar-acme",
            ACME,
            &format!("{DEPS}\nplugins = [\"oems/acme/plugins/probe\"]"),
        ),
    );
    write(
        &case.repo,
        "oems/acme/plugins/probe/plugin.toml",
        "name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\n\n[entry]\nexec = [\"run.sh\"]\n",
    );
    git(&case.repo, &["init", "-q", "-b", "main"]);
    git(&case.repo, &["add", "."]);
    git(&case.repo, &["commit", "-qm", "fixture"]);
    let commit = git(&case.repo, &["rev-parse", "HEAD"]);
    let tmp = case.home.tmp_dir().unwrap();
    let indexed = VendorIndex::from_commit(&tmp, &case.repo, &commit).unwrap();
    assert_eq!(indexed.absent.len(), 2);
    let declared =
        plugin::vendor::declared(&tmp, &case.repo, "lunar", &commit, || Ok(Vec::new())).unwrap();
    assert_eq!(declared.plugins.len(), 1);
    let lock = Lock::default();
    let tree = vendor::RepoRecord {
        id: "lunar".to_string(),
        record: vendor::VendorRecord {
            repo: "r".to_string(),
            commit: None,
            dirty: true,
            path: Some(case.repo.display().to_string()),
            head: None,
            tag: None,
        },
    };
    let (uses, warnings) = plugin::vendor::staged_uses(&case.project, &lock, &[tree]);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(uses[0].name.as_deref(), Some("probe"));
    lock.save(&case.project.root).unwrap();
    let shown = vendor::show(&case.project, &case.home).unwrap();
    let vendor = shown.vendors[0].manifest.as_ref().unwrap();
    assert_eq!(
        vendor.members[0].requires[1].to_string(),
        "lunar-beta (optional, oems/beta)"
    );
    let value = serde_json::to_value(shown).unwrap();
    let deps = &value["vendors"][0]["manifest"]["members"][0]["requires"];
    assert_eq!(deps[0], "lunar");
    assert_eq!(
        deps[1],
        json!({"id": "lunar-beta", "namespace": "oems/beta", "optional": true})
    );
}

fn plan(case: &Case, ids: &[(&str, FeatureMode)]) -> Vec<Problem> {
    let references: Vec<_> = ids
        .iter()
        .map(|(name, mode)| FeatureRef {
            name: name.to_string(),
            mode: *mode,
        })
        .collect();
    let project = Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join(PROJECT)).unwrap();
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let specs = feature::load_specs(&case.repo, &references).unwrap();
    let plan = feature::plan(
        &references,
        &specs,
        project.source("android16-6.12").unwrap(),
        "probe",
    )
    .unwrap();
    let text = feature::config_fragment(&plan, &[])
        .map(|frag| frag.text)
        .unwrap_or_default();
    relations::check(
        &index,
        &plan,
        &kconfig::parse_fragment(&text),
        &Default::default(),
    )
    .unwrap()
}

#[test]
fn build_relations_explain_why_targets_are_unavailable() {
    use FeatureMode::{Builtin, Module};
    let case = fixture("build", false);
    feat(
        &case.repo,
        "oems/acme/a",
        "requires = [\"oems/acme/b\"]",
        "",
    );
    feat(
        &case.repo,
        "oems/acme/b",
        "requires = [\"oems/beta/x\"]",
        "",
    );
    feat(
        &case.repo,
        "oems/acme/c",
        "corequires = [\"oems/beta/x\"]",
        "",
    );
    feat(
        &case.repo,
        "oems/acme/d",
        // The repeated optional entry still gives one note.
        "optional = [\n  \"oems/beta/x\",\n  \"oems/beta/x\",\n]\nafter = [\"oems/beta/x\"]\nconflicts = [\"oems/beta/x\"]",
        "",
    );
    contributor(&case.repo);
    let errors = |ids: &[(&str, FeatureMode)], text: &str| {
        let found = plan(&case, ids);
        assert!(
            found.iter().any(|p| p.code == "E-REL"
                && p.message.contains(text)
                && p.message.contains(MISSING)),
            "{found:?}"
        );
    };
    errors(
        &[("oems/acme/a", Builtin), ("oems/acme/b", Builtin)],
        "requires chain oems/acme/a -> oems/acme/b -> oems/beta/x",
    );
    errors(&[("oems/acme/c", Builtin)], "corequires oems/beta/x");
    errors(
        &[("oems/acme/d", Module)],
        "optional chain oems/acme/d -> oems/beta/x",
    );
    errors(
        &[("oems/acme/part", Builtin)],
        "contributes to oems/beta/host",
    );
    let builtin = plan(&case, &[("oems/acme/d", Builtin)]);
    assert_eq!(builtin.len(), 1, "{builtin:?}");
    assert_eq!(builtin[0].code, "N-OFF");
    assert!(builtin[0].message.contains(MISSING));
    let mut project = Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join(PROJECT)).unwrap();
    project.root = case.project.root.clone();
    project.profiles.insert(
        "probe".into(),
        Profile::parse(
            r#"name = "probe"
source = "android16-6.12"
features = ["oems/acme/d"]
"#,
        )
        .unwrap(),
    );
    let input = VendorInput::dir(case.repo.clone());
    let resolved = lunar_core::build::show::resolve(&project, &case.home, "probe", &input).unwrap();
    assert!(
        resolved
            .warnings
            .iter()
            .any(|msg| msg.starts_with("N-OFF note ") && msg.contains(MISSING)),
        "{:?}",
        resolved.warnings
    );
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let err = index
        .resolve(&["oems/beta/x".into()])
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains(
            "belongs to vendor lunar-beta, which is not loaded (optional for vendor lunar-acme)"
        ),
        "{err}"
    );
}

#[test]
fn profile_and_board_names_use_absent_vendor_diagnostics() {
    let case = fixture("layers", false);
    feat(&case.repo, "oems/acme/a", "", "");
    let mut project = Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join(PROJECT)).unwrap();
    project.root = case.project.root.clone();
    project.devices = Default::default();
    project
        .devices
        .socs
        .insert("sample".into(), toml::from_str("").unwrap());
    project
        .devices
        .oems
        .insert("acme".into(), toml::from_str("").unwrap());
    let mut set_device = |body: &str| {
        project.devices.devices.insert(
            "sample".into(),
            toml::from_str(&format!(
                r#"soc = "sample"
oem = "acme"

[kernel]
"android16-6.12" = {{
  status = "supported",
{body}
}}
"#
            ))
            .unwrap(),
        );
    };
    set_device(
        r#"  features = [
    "oems/beta/board",
  ],"#,
    );
    let parse = |body| {
        Profile::parse(&format!(
            "name = \"probe\"\nsource = \"android16-6.12\"\n{body}"
        ))
        .unwrap()
    };
    let input = VendorInput::dir(case.repo.clone());
    let resolve = |project: &mut Project, profile| {
        project.profiles.insert("probe".into(), profile);
        lunar_core::build::show::resolve(project, &case.home, "probe", &input)
    };
    for (body, id) in [
        ("features = [\"oems/beta/profile\"]", "oems/beta/profile"),
        ("device = \"sample\"", "oems/beta/board"),
    ] {
        let err = resolve(&mut project, parse(body)).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "{id} belongs to vendor lunar-beta, which is not loaded"
            )),
            "{err}"
        );
    }
    let branch = project
        .devices
        .devices
        .get_mut("sample")
        .unwrap()
        .kernel
        .get_mut("android16-6.12")
        .unwrap();
    branch.features = Default::default();
    branch.exclude = vec!["oems/beta/exclude".into()];
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let merged = project
        .devices
        .resolve("sample", "android16-6.12", None, &|_| None, &|name| {
            index.ids_of(name)
        })
        .unwrap();
    assert!(
        merged
            .warnings
            .iter()
            .any(|msg| msg.contains("exclude oems/beta/exclude matches no feature"))
    );
    project
        .devices
        .oems
        .get_mut("acme")
        .unwrap()
        .kernel
        .entry("android16-6.12".into())
        .or_default();
    for (source, rel, missing) in [
        ("oems/beta/source", "", "oems/beta/source"),
        (
            "oems/acme/a",
            "requires = [\"oems/beta/required\"]",
            "oems/beta/required",
        ),
        (
            "oems/acme/a",
            "conflicts = [\"oems/beta/conflict\"]",
            "oems/beta/conflict",
        ),
    ] {
        let oem = project
            .devices
            .oems
            .get_mut("acme")
            .unwrap()
            .kernel
            .get_mut("android16-6.12")
            .unwrap();
        oem.relations.clear();
        oem.relations
            .insert(source.into(), toml::from_str(rel).unwrap());
        let err = resolve(&mut project, parse("device = \"sample\""))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("{missing}: {MISSING}")), "{err}");
    }
}

#[test]
fn key_selects_its_own_feature_and_names_an_absent_vendor() {
    use plugin::keys::{KeySource, Registry};
    let case = fixture("keys", false);
    feat(&case.repo, "core/probe", "", "");
    let index = VendorIndex::from_dir(&case.repo).unwrap();
    let registry = |id: &str| {
        let text = format!(
            r#"schema = 1
name = "probe"
version = "1.0.0"
table = "probe"

[keys]
"probe.on" = {{
  description = "A fixture",
  selects = [
    {id:?},
  ],
  since = "1.0.0",
  type = "bool",
}}
"#
        );
        let manifest = plugin::discover::check(Path::new("plugins/probe"), &text).unwrap();
        Registry::of(&[(
            manifest,
            KeySource {
                plugin: "probe".into(),
                from: "vendor:lunar".into(),
                commit: None,
                dir: "plugins/probe".into(),
                vendor: Some("lunar".into()),
            },
        )])
        .unwrap()
    };
    registry("core/probe").check_selects(&index).unwrap();
    let err = registry("oems/beta/x")
        .check_selects(&index)
        .unwrap_err()
        .to_string();
    assert!(err.contains(MISSING), "{err}");
}
