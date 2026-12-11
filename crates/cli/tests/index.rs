// SPDX-License-Identifier: Apache-2.0
//! `lunar index` on index repositories without the network: the releases
//! that it reads from remotes are covered by the unit tests of the index
//! module, which stand local repositories in for the remotes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("index-tests")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn lunar(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lunar"))
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stdout)))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

const INDEX: &str = "schema = 1\nhosts = [\n  \"github.com\",\n]\n";
const ENTRY: &str = "schema = 1\nid = \"tools\"\nurl = \"https://github.com/someone/tools\"\nowners = [\n  \"someone\",\n]\nreleases = [\n  {\n    tag = \"v1\",\n  },\n]\n";
const DERIVED: &str = "# Written by `lunar index bless`; do not edit.\nschema = 1\nid = \"tools\"\n\nreleases = [\n  {\n    tag = \"v1\",\n    commit = \"0123456789abcdef0123456789abcdef01234567\",\n    kind = \"plugins\",\n    name = \"Tools\",\n    license = \"MIT\",\n  },\n]\n";

/// An index with one entry and its derived file, as `lunar index bless`
/// writes it.
fn index(name: &str) -> PathBuf {
    let root = dir(name);
    write(&root, "index.toml", INDEX);
    write(&root, "vendors/tools.toml", ENTRY);
    write(&root, "derived/tools.toml", DERIVED);
    root
}

#[test]
fn check_reads_the_index_in_the_current_directory_without_the_network() {
    let root = index("pass");
    let output = lunar(&root, &["index", "check"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "1 entries, 0 release(s) read: 0 error(s)\n"
    );
    let output = lunar(&root, &["--json", "index", "check"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = json(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["entries"], 1);
    assert_eq!(value["checked"], serde_json::json!([]));
    assert_eq!(value["problems"], serde_json::json!([]));
}

#[test]
fn check_prints_one_line_per_problem_and_exits_4() {
    let root = index("problems");
    write(
        &root,
        "vendors/tools.toml",
        &ENTRY.replace("github.com", "gitlab.com"),
    );
    write(
        &root,
        "derived/stray.toml",
        "schema = 1\nid = \"stray\"\nreleases = []\n",
    );
    let output = lunar(&root, &["index", "check"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(
        stdout(&output),
        "E-INDEX error vendors/tools.toml url names host gitlab.com, which hosts of index.toml does not list\n\
         E-INDEX error derived/stray.toml vendors/stray.toml does not exist; a derived file belongs to an entry\n\
         1 entries, 0 release(s) read: 2 error(s)\n"
    );
    let value = json(&lunar(&root, &["--json", "index", "check"]));
    let problems = value["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 2);
    assert_eq!(problems[0]["code"], "E-INDEX");
    assert_eq!(problems[0]["file"], "vendors/tools.toml");
}

#[test]
fn errors_of_the_command_have_codes() {
    // Not an index.
    let empty = dir("empty");
    for args in [
        &["--json", "index", "check"][..],
        &["--json", "index", "bless"],
    ] {
        let output = lunar(&empty, args);
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        assert_eq!(json(&output)["error"]["code"], "index.invalid", "{args:?}");
    }
    // An entry that the index does not have.
    let root = index("errors");
    let output = lunar(&root, &["--json", "index", "check", "nobody"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "index.not_found");
    let output = lunar(&root, &["--json", "index", "bless", "nobody"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "index.not_found");
    // A base that is not a commit.
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    let output = lunar(&root, &["--json", "index", "check", "--base", "nope"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "cli.argument_invalid");
}

#[test]
fn bless_without_new_releases_writes_nothing() {
    let root = index("bless");
    let output = lunar(&root, &["index", "bless"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "0 file(s) written, 0 row(s) added, 0 error(s); review the diff\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("derived/tools.toml")).unwrap(),
        DERIVED
    );
}

// The index cache of lunar's user and the commands that read it. The tests
// write the cache as `lunar index update` leaves it, from a local
// repository, and read it with --offline: they never use the network.

use lunar_core::index::OFFICIAL_INDEX;
use lunar_core::index::cache;
use lunar_core::index::format::{Derived, DerivedPlugin, DerivedRelease, EntryKind, Kind};
use lunar_core::plugin::Permission;
use lunar_core::plugin::api::Stage;

const ACME_INDEX: &str = "https://github.com/acme/lunar-index";
const PLUGINS_URL: &str = "https://github.com/lunar-example/plugins";
const VENDOR_URL: &str = "https://github.com/lunar-example/vendor";

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// lunar with the cache and home of the test below `base`.
fn lunar_in(base: &Path, cwd: &Path, args: &[&str]) -> Output {
    lunar_with(base, cwd, Path::new("/dev/null"), args)
}

/// [`lunar_in`] with the global git configuration `gitconfig`.
fn lunar_with(base: &Path, cwd: &Path, gitconfig: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lunar"))
        .current_dir(cwd)
        .args(args)
        .env("HOME", base.join("home"))
        .env("XDG_CACHE_HOME", base.join("cache"))
        .env_remove("LUNAR_HOME")
        .env("GIT_CONFIG_GLOBAL", gitconfig)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn commit(n: u8) -> String {
    format!("{n:x}").repeat(40)
}

fn row(tag: &str, n: u8, kind: Kind, lunar: &str) -> DerivedRelease {
    DerivedRelease {
        tag: tag.to_string(),
        commit: commit(n),
        kind,
        name: String::new(),
        description: None,
        license: "Apache-2.0".to_string(),
        lunar: Some(lunar.to_string()),
        namespace: (kind == Kind::Features).then(String::new),
        branches: if kind == Kind::Features {
            vec!["*".to_string()]
        } else {
            Vec::new()
        },
        requires: Vec::new(),
        members: Vec::new(),
        rust: false,
        plugins: Vec::new(),
    }
}

fn plugin(name: &str, permission: Permission, summary: &str) -> DerivedPlugin {
    DerivedPlugin {
        name: name.to_string(),
        vendor: None,
        version: "1".to_string(),
        summary: summary.to_string(),
        permission,
        entry: Some(EntryKind::Cargo),
        hooks: Vec::new(),
        table: None,
        keys: Vec::new(),
        commands: Vec::new(),
        reads: Vec::new(),
        data: Vec::new(),
        requires: Vec::new(),
    }
}

/// Writes an entry and its derived file into the index `work`.
fn entry(work: &Path, url: &str, rows: Vec<(DerivedRelease, Option<&str>)>) {
    let id = |rows: &[(DerivedRelease, Option<&str>)]| rows[0].0.name.clone();
    let id = id(&rows);
    let releases: String = rows
        .iter()
        .map(|(row, yanked)| match yanked {
            Some(reason) => format!(
                "  {{\n    tag = \"{}\",\n    yanked = \"{reason}\",\n  }},\n",
                row.tag
            ),
            None => format!("  {{\n    tag = \"{}\",\n  }},\n", row.tag),
        })
        .collect();
    let entry = format!(
        "schema = 1\nid = \"{id}\"\nurl = \"{url}\"\nowners = [\n  \"someone\",\n]\nreleases = [\n{releases}]\n"
    );
    let derived = Derived {
        schema: 1,
        id: id.clone(),
        releases: rows
            .into_iter()
            .map(|(mut row, _)| {
                row.name = format!("The {id} vendor");
                row
            })
            .collect(),
    };
    write(work, &format!("vendors/{id}.toml"), &entry);
    write(
        work,
        &format!("derived/{id}.toml"),
        &derived.render().unwrap(),
    );
}

/// The official index of the tests: `lunar` with features and the
/// plugins vendor `lunar-plugins` (one yanked release, one for a newer
/// lunar).
fn official(work: &Path) {
    write(work, "index.toml", INDEX);
    let mut lunar = row("v0.5.0", 1, Kind::Features, "0.1");
    lunar.name = "lunar".to_string();
    lunar.description = Some("LunarKernel features".to_string());
    entry(work, VENDOR_URL, vec![(lunar, None)]);
    let plugins = |tag: &str, n: u8, lunar: &str| {
        let mut row = row(tag, n, Kind::Plugins, lunar);
        row.name = "lunar-plugins".to_string();
        row.description = Some("Official lunar plugins".to_string());
        row.requires = vec![lunar_core::build::vendor_manifest::VendorDep::Hard(
            "lunar".to_string(),
        )];
        let mut publish = plugin("publish", Permission::Host, "Publishes a release");
        publish.commands = vec!["publish".to_string()];
        let mut stress = plugin("zram-stress", Permission::Sandbox, "Stresses zram in QEMU");
        stress.hooks = vec![Stage::Plan];
        row.plugins = vec![publish, stress];
        row
    };
    entry(
        work,
        PLUGINS_URL,
        vec![
            (plugins("v0.1.0", 2, "0.1"), Some("publish fails")),
            (plugins("v0.2.0", 3, "0.1"), None),
            (plugins("v0.3.0", 4, "999.0"), None),
        ],
    );
}

/// The cache of lunar's user below `base` holding `url` at the commit of
/// the index files in `work`, as `lunar index update` leaves it.
fn cache_index(base: &Path, url: &str, work: &Path) {
    git(work, &["init", "-q", "-b", "main"]);
    git(work, &["add", "-A"]);
    git(work, &["commit", "-q", "-m", "index"]);
    let dir = base.join("cache/lunar/index");
    fs::create_dir_all(&dir).unwrap();
    for path in [base.join("cache/lunar"), dir.clone()] {
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    }
    let key = cache::key(url).unwrap();
    let repo = dir.join(&key);
    git(
        base,
        &[
            "init",
            "-q",
            "--bare",
            "--template=",
            repo.to_str().unwrap(),
        ],
    );
    fs::set_permissions(&repo, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    git(
        &repo,
        &[
            "fetch",
            "-q",
            work.to_str().unwrap(),
            "+refs/heads/main:refs/lunar/index",
        ],
    );
    let normalized = lunar_core::config::trust::normalize(url).unwrap();
    fs::write(
        dir.join(format!("{key}.toml")),
        format!("schema = 1\nurl = \"{normalized}\"\nfetched = \"2026-12-07T00:00:00Z\"\n"),
    )
    .unwrap();
}

/// Compares `actual` with `tests/golden/<name>`; `LUNAR_BLESS=1` writes it.
fn golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("LUNAR_BLESS").is_some_and(|v| v == "1") {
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

/// `text` with the commits of the tests' git repositories replaced.
fn masked(text: &str, commits: &[&str]) -> String {
    let mut text = text.to_string();
    for (i, commit) in commits.iter().enumerate() {
        text = text.replace(commit, &format!("<index commit {i}>"));
    }
    text
}

fn head(work: &Path) -> String {
    let output = Command::new("git")
        .args(["-C", work.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[test]
fn outside_a_project_the_official_index_is_searched() {
    let base = dir("outside");
    let work = base.join("official");
    official(&work);
    cache_index(&base, OFFICIAL_INDEX, &work);
    let commit = head(&work);
    let nowhere = base.join("nowhere");
    fs::create_dir_all(&nowhere).unwrap();
    let run = |args: &[&str]| {
        let output = lunar_in(&base, &nowhere, args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        masked(&stdout(&output), &[&commit])
    };
    for (name, args) in [
        (
            "index-vendor-search",
            &["vendor", "search", "--offline"][..],
        ),
        (
            "index-vendor-info",
            &["vendor", "info", "--offline", "lunar-plugins"],
        ),
        ("index-plugin-search", &["plugin", "search", "--offline"]),
        ("index-list", &["index", "list"]),
    ] {
        golden(&format!("text/{name}.txt"), &run(args));
        let json_args = [&["--json"][..], args].concat();
        golden(&format!("json/{name}.json"), &run(&json_args));
    }
    assert_eq!(
        run(&["vendor", "search", "--offline", "PUBLISH", "official"]),
        "lunar/lunar-plugins  v0.2.0  plugins  Official lunar plugins\n"
    );
    assert_eq!(
        run(&["vendor", "search", "--offline", "nothing"]),
        "no vendor of the indexes matches\n"
    );
    assert_eq!(
        run(&["plugin", "search", "--offline", "qemu"]),
        "zram-stress  sandbox  lunar/lunar-plugins  Stresses zram in QEMU\n\
         add a vendor with: lunar vendor add lunar-plugins\n"
    );
    let output = lunar_in(
        &base,
        &nowhere,
        &["--json", "vendor", "info", "--offline", "nothing"],
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "index.not_found");
}

/// `vendor info` of a repository with features shows its root
/// namespace, its members and whether it has Rust features; lunar's
/// namespace is the root.
#[test]
fn vendor_info_shows_the_namespace_members_and_rust_of_features() {
    let base = dir("info-features");
    let work = base.join("official");
    official(&work);
    let mut acme = row("v1", 5, Kind::Features, "0.1");
    acme.name = "acme".to_string();
    // A multi-line description prints on one line.
    acme.description = Some("The acme kit.\r\n  Its\tdrivers.\n".to_string());
    acme.namespace = Some("acme".to_string());
    // An optional entry in the root namespace says only that it is optional.
    let optional = serde_json::json!({
        "id": "acme-extra",
        "namespace": "",
        "optional": true,
    });
    acme.requires = vec![
        lunar_core::build::vendor_manifest::VendorDep::Hard("lunar".to_string()),
        serde_json::from_value(optional).unwrap(),
    ];
    acme.members = ["acme-sub", "acme-oem"]
        .iter()
        .map(|id| lunar_core::index::format::DerivedMember {
            id: id.to_string(),
            namespace: format!("acme/{}", id.trim_start_matches("acme-")),
            requires: Vec::new(),
        })
        .collect();
    acme.rust = true;
    entry(
        &work,
        "https://github.com/acme-example/acme",
        vec![(acme, None)],
    );
    cache_index(&base, OFFICIAL_INDEX, &work);
    let nowhere = base.join("nowhere");
    fs::create_dir_all(&nowhere).unwrap();
    let output = lunar_in(&base, &nowhere, &["vendor", "info", "--offline", "acme"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "vendor:      lunar/acme\n\
         url:         https://github.com/acme-example/acme\n\
         owners:      someone\n\
         kind:        features\n\
         name:        The acme vendor\n\
         description: The acme kit. Its drivers.\n\
         license:     Apache-2.0\n\
         namespace:   acme\n\
         members:     acme-sub, acme-oem\n\
         rust:        yes\n\
         latest:      v1\n\
         releases:\n  v1  555555555555\n\
         requires (release v1): lunar, acme-extra (optional)\n"
    );
    // The JSON carries the row as it is.
    let output = lunar_in(
        &base,
        &nowhere,
        &["--json", "vendor", "info", "--offline", "acme"],
    );
    let value = json(&output);
    assert_eq!(value["release"]["namespace"], "acme");
    assert_eq!(value["release"]["members"][1]["id"], "acme-oem");
    assert_eq!(value["release"]["rust"], true);
    // lunar: the root namespace, no members, no Rust features.
    let output = lunar_in(&base, &nowhere, &["vendor", "info", "--offline", "lunar"]);
    let text = stdout(&output);
    assert!(
        text.contains("namespace:   (root)\nrust:        no\n"),
        "{text}"
    );
    assert!(!text.contains("members:"), "{text}");
}

#[test]
fn without_a_cache_the_offline_commands_are_unavailable() {
    let base = dir("no-cache");
    let nowhere = base.join("nowhere");
    fs::create_dir_all(&nowhere).unwrap();
    for args in [
        &["--json", "vendor", "search", "--offline"][..],
        &["--json", "vendor", "info", "--offline", "lunar"],
        &["--json", "plugin", "search", "--offline", "publish"],
    ] {
        let output = lunar_in(&base, &nowhere, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert_eq!(json(&output)["error"]["code"], "index.unavailable");
    }
    let output = lunar_in(&base, &nowhere, &["index", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!(
            "NAME   URL{}  COMMIT  FETCHED\nlunar  {OFFICIAL_INDEX}  -       not fetched\n",
            " ".repeat(OFFICIAL_INDEX.len() - 3)
        )
    );
    // A cache that others may write is refused.
    fs::create_dir_all(base.join("cache/lunar/index")).unwrap();
    fs::set_permissions(
        base.join("cache/lunar/index"),
        std::os::unix::fs::PermissionsExt::from_mode(0o777),
    )
    .unwrap();
    let output = lunar_in(&base, &nowhere, &["--json", "index", "list"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "index.unavailable");
}

#[test]
fn a_project_reads_its_indexes_after_the_official_one() {
    let base = dir("project");
    let work = base.join("official");
    official(&work);
    cache_index(&base, OFFICIAL_INDEX, &work);
    let acme = base.join("acme");
    write(&acme, "index.toml", INDEX);
    let mut tools = row("v1", 5, Kind::Plugins, "0.1");
    tools.name = "lunar-plugins".to_string();
    entry(
        &acme,
        "https://github.com/acme/plugins",
        vec![(tools, None)],
    );
    cache_index(&base, ACME_INDEX, &acme);
    let project = base.join("project");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project");
    let copied = Command::new("cp")
        .args(["-r", fixture.to_str().unwrap(), project.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(copied.status.success(), "{copied:?}");
    let lunar_toml = fs::read_to_string(project.join("lunar.toml")).unwrap();
    fs::write(
        project.join("lunar.toml"),
        format!("index = [\n  {{\n    name = \"acme\",\n    url = \"{ACME_INDEX}\",\n  }},\n]\n\n{lunar_toml}"),
    )
    .unwrap();
    // The index needs trust.
    let output = lunar_in(&base, &project, &["--json", "index", "list"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "trust.unconfirmed");
    let trust = fs::read_to_string(project.join("trust.toml")).unwrap();
    fs::write(
        project.join("trust.toml"),
        trust.replace(
            "trusted = [\n",
            "trusted = [\n  {\n    url = \"github.com/acme/lunar-index\",\n  },\n\n",
        ),
    )
    .unwrap();
    let output = lunar_in(&base, &project, &["--json", "index", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let names: Vec<String> = json(&output)["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["lunar", "acme"]);
    // One ID of two repositories.
    let output = lunar_in(
        &base,
        &project,
        &["--json", "vendor", "info", "--offline", "lunar-plugins"],
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let value = json(&output);
    assert_eq!(value["error"]["code"], "index.ambiguous");
    assert_eq!(
        value["error"]["next"],
        serde_json::json!([
            "lunar vendor info lunar/lunar-plugins",
            "lunar vendor info acme/lunar-plugins"
        ])
    );
    let output = lunar_in(
        &base,
        &project,
        &["vendor", "info", "--offline", "acme/lunar-plugins"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        stdout(&output).starts_with("vendor:  acme/lunar-plugins\n"),
        "{}",
        stdout(&output)
    );
    // The fixture lists a vendor `lunar` from another URL: its ID is
    // taken, it is not listed.
    let output = lunar_in(
        &base,
        &project,
        &["vendor", "search", "--offline", "features"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "lunar/lunar (ID taken)  v0.5.0  features  LunarKernel features\n"
    );
    let fixture_url = "git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git";
    let output = lunar_in(
        &base,
        &project,
        &["--json", "vendor", "search", "--offline", "features"],
    );
    let value = json(&output);
    assert_eq!(value["vendors"][0]["listed"], serde_json::Value::Null);
    assert_eq!(value["vendors"][0]["id_taken_by"], fixture_url);
    let output = lunar_in(&base, &project, &["vendor", "info", "--offline", "lunar"]);
    assert!(
        stdout(&output).contains("project:     ID taken: lunar.toml lists vendor lunar from "),
        "{}",
        stdout(&output)
    );
    // Listed by its URL, whatever the ID.
    let lunar_toml = fs::read_to_string(project.join("lunar.toml")).unwrap();
    fs::write(
        project.join("lunar.toml"),
        lunar_toml.replacen(fixture_url, VENDOR_URL, 1),
    )
    .unwrap();
    let trust = fs::read_to_string(project.join("trust.toml")).unwrap();
    fs::write(
        project.join("trust.toml"),
        trust.replace(
            "trusted = [\n",
            "trusted = [\n  {\n    url = \"github.com/lunar-example/vendor\",\n  },\n\n",
        ),
    )
    .unwrap();
    let output = lunar_in(
        &base,
        &project,
        &["vendor", "search", "--offline", "features"],
    );
    assert_eq!(
        stdout(&output),
        "lunar/lunar (listed)  v0.5.0  features  LunarKernel features\n",
        "{output:?}"
    );
    let output = lunar_in(&base, &project, &["vendor", "info", "--offline", "lunar"]);
    assert!(
        stdout(&output).contains("project:     listed as lunar, locked at "),
        "{output:?}"
    );
}

/// `lunar index update` without the network: a global git configuration
/// rewrites the official URL, so lunar refuses to fetch it.
#[test]
fn index_update_says_why_an_index_was_not_fetched_and_exits_1() {
    let base = dir("update");
    let nowhere = base.join("nowhere");
    fs::create_dir_all(&nowhere).unwrap();
    let gitconfig = base.join("gitconfig");
    fs::write(
        &gitconfig,
        "[url \"file:///nonexistent/\"]\n\tinsteadOf = https://github.com/\n",
    )
    .unwrap();
    let update = |args: &[&str]| {
        let output = lunar_with(&base, &nowhere, &gitconfig, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        output
    };
    let reason = "the URL is rewritten by git configuration";
    // Never fetched: unavailable.
    let value = json(&update(&["--json", "index", "update"]));
    assert_eq!(value["indexes"][0]["state"], "unavailable");
    assert_eq!(value["indexes"][0]["reason"], reason);
    // Fetched before: the cache stays, and is what the index reads.
    let work = base.join("official");
    official(&work);
    cache_index(&base, OFFICIAL_INDEX, &work);
    let commit = head(&work);
    assert_eq!(
        stdout(&update(&["index", "update"])),
        format!("lunar  {OFFICIAL_INDEX}  not fetched: {reason}\n")
    );
    let value = json(&update(&["--json", "index", "update"]));
    assert_eq!(value["indexes"][0]["state"], "cached");
    assert_eq!(value["indexes"][0]["commit"], commit.as_str());
    assert_eq!(value["indexes"][0]["entries"], 2);
    // The commands that search read the cache, with a warning.
    let output = lunar_with(&base, &nowhere, &gitconfig, &["vendor", "search", "zram"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(&format!("index lunar could not be fetched ({reason})")),
        "{output:?}"
    );
}

/// `lunar vendor add` in a project as `lunar init` writes it, on the paths
/// that stop before any index is read: the arguments, and a project without
/// the lunar vendor that adds another vendor first.
#[test]
fn vendor_add_stops_on_its_arguments_before_the_network() {
    let base = dir("vendor-add");
    let project = base.join("project");
    let output = lunar_in(&base, &base, &["init", project.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = |args: &[&str]| {
        let output = lunar_in(&base, &project, args);
        (output.status.code(), stdout(&output))
    };
    // --vendor-dir is not an option of the command.
    let output = lunar_in(
        &base,
        &project,
        &["vendor", "add", "lunar", "--vendor-dir", "../vendor"],
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--vendor-dir"),
        "{output:?}"
    );
    // --local names the clone of one vendor.
    let (code, text) = run(&[
        "--json",
        "vendor",
        "add",
        "lunar",
        "lunar-plugins",
        "--local",
        "../x",
    ]);
    assert_eq!(code, Some(4), "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["error"]["code"], "cli.argument_invalid");
    // Without the lunar vendor, it comes first.
    let (code, text) = run(&["--json", "vendor", "add", "lunar-plugins"]);
    assert_eq!(code, Some(4), "{text}");
    golden("json/vendor-add-lunar-first.json", &text);
    let (code, _) = run(&["vendor", "add", "lunar-plugins"]);
    assert_eq!(code, Some(4));
    let output = lunar_in(&base, &project, &["vendor", "add", "lunar-plugins"]);
    golden(
        "text/vendor-add-lunar-first.txt",
        &String::from_utf8_lossy(&output.stderr),
    );
    // The project still loads for nothing else.
    let (code, text) = run(&["--json", "vendor", "show"]);
    assert_eq!(code, Some(4), "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["error"]["code"], "config.invalid");
}

#[test]
fn vendor_update_and_remove_stop_on_their_arguments_before_the_network() {
    let base = dir("vendor-update");
    let project = base.join("project");
    let output = lunar_in(&base, &base, &["init", project.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // A vendor entry without a tag, written by hand.
    let toml = fs::read_to_string(project.join("lunar.toml")).unwrap();
    fs::write(
        project.join("lunar.toml"),
        toml.replacen(
            "\n[release]",
            "vendor = [\n  {\n    id = \"lunar\",\n    local = \"../vendor\",\n    url = \"https://example.com/vendor.git\",\n  },\n]\n\n[release]",
            1,
        ),
    )
    .unwrap();
    let output = lunar_in(
        &base,
        &project,
        &["trust", "add", "https://example.com/vendor.git"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = |args: &[&str]| {
        let output = lunar_in(&base, &project, args);
        (output.status.code(), stdout(&output))
    };
    // --tag names the release of one vendor.
    let (code, text) = run(&[
        "--json", "vendor", "update", "lunar", "other", "--tag", "v1",
    ]);
    assert_eq!(code, Some(4), "{text}");
    golden("json/vendor-update-tag-one.json", &text);
    let (code, text) = run(&["--json", "vendor", "update", "other"]);
    assert_eq!(code, Some(4), "{text}");
    assert_eq!(json_text(&text)["error"]["code"], "cli.argument_invalid");
    // Nothing has a tag: nothing to update, and no index is read.
    let (code, text) = run(&["--json", "vendor", "update"]);
    assert_eq!(code, Some(0), "{text}");
    golden("json/vendor-update-nothing.json", &text);
    let (code, text) = run(&["vendor", "update"]);
    assert_eq!(code, Some(0), "{text}");
    golden("text/vendor-update-nothing.txt", &text);
    assert!(!base.join("cache/lunar").exists());
    // lunar stays; a vendor that is not listed cannot be removed.
    let (code, text) = run(&["--json", "vendor", "remove", "lunar"]);
    assert_eq!(code, Some(4), "{text}");
    golden("json/vendor-remove-lunar.json", &text);
    let (code, text) = run(&["--json", "vendor", "remove", "other"]);
    assert_eq!(code, Some(4), "{text}");
    assert_eq!(json_text(&text)["error"]["code"], "cli.argument_invalid");
    let output = lunar_in(&base, &project, &["vendor", "remove"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
}

fn json_text(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}
