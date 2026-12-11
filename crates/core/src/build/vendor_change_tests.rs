// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor add` end to end: a project as `lunar init` writes it, an
//! official index and vendor repositories, all local repositories that
//! stand in for their URLs ([`Remotes`]).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{
    AddOptions, AddReport, AddRequest, Fault, Sources, add_with, import, with_fault, with_faults,
};
use crate::build::vendor;
use crate::build::vendor_manifest::VendorDep;
use crate::config::Project;
use crate::config::lock::Lock;
use crate::config::trust::{Confirmer, PluginLevel, Trust};
use crate::index::OFFICIAL_INDEX;
use crate::index::cache::Cache;
use crate::index::catalog_tests::Fixture;
use crate::index::format::{
    Derived, DerivedMember, DerivedPlugin, DerivedRelease, EntryKind, Kind,
};
use crate::index::tests::{git, write};
use crate::infra::error::error_report;
use crate::infra::home::{Home, remove_tree};
use crate::plugin::Permission;

const LUNAR_URL: &str = "https://github.com/lunar-example/vendor";
const PLUGINS_URL: &str = "https://github.com/lunar-example/lunar-plugins";
const TOOLS_URL: &str = "https://github.com/lunar-example/tools";
const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

fn plugin_toml(name: &str) -> String {
    format!("name = \"{name}\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n")
}

/// The root vendor.toml of a vendor without features.
fn plugins_vendor_toml(id: &str, requires: &str, plugin: &str) -> String {
    format!(
        "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nvisibility = \"public\"\n{requires}plugins = [\"{plugin}\"]\n\n[license]\nspdx = \"Apache-2.0\"\n"
    )
}

/// A row of the derived file for `files` of a release.
fn row(tag: &str, commit: &str, kind: Kind) -> DerivedRelease {
    DerivedRelease {
        tag: tag.to_string(),
        commit: commit.to_string(),
        kind,
        name: "name".to_string(),
        description: None,
        license: "Apache-2.0".to_string(),
        lunar: Some("0.1".to_string()),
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

fn derived_plugin(name: &str, entry: EntryKind) -> DerivedPlugin {
    DerivedPlugin {
        name: name.to_string(),
        vendor: None,
        version: "1".to_string(),
        summary: String::new(),
        permission: Permission::Sandbox,
        entry: Some(entry),
        hooks: Vec::new(),
        table: None,
        keys: Vec::new(),
        commands: Vec::new(),
        reads: Vec::new(),
        data: Vec::new(),
        requires: Vec::new(),
    }
}

fn plugins_dep(id: &str) -> VendorDep {
    toml::from_str::<toml::Table>(&format!("d = {{ id = \"{id}\", features = false }}"))
        .unwrap()["d"]
        .clone()
        .try_into()
        .unwrap()
}

/// A confirmer that answers `yes` and keeps what it was shown.
struct Answer {
    yes: bool,
    shown: Mutex<String>,
}

impl Answer {
    fn new(yes: bool) -> Self {
        Self {
            yes,
            shown: Mutex::new(String::new()),
        }
    }
}

impl Confirmer for Answer {
    fn ask(&self, shown: &str, _question: &str) -> bool {
        self.shown.lock().unwrap().push_str(shown);
        self.yes
    }
}

/// A project as `lunar init` writes it, an official index, and the
/// vendor repositories that its entries name.
struct World {
    base: PathBuf,
    root: PathBuf,
    home: Home,
    index: Fixture,
    official: PathBuf,
}

impl World {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("lunar-vendor-add-{name}-{}", std::process::id()));
        let _ = remove_tree(&base);
        let root = base.join("project");
        crate::config::init::init(&root, &["android14-6.1".to_string()]).unwrap();
        let home = Home::new(base.join("home"));
        home.ensure().unwrap();
        let mut index = Fixture::new(&format!("add-{name}"));
        let official = index.index(OFFICIAL_INDEX, "official").work;
        Self {
            base,
            root,
            home,
            index,
            official,
        }
    }

    /// A repository with `files` on main that stands in for `url`; its
    /// clone to commit and tag in.
    fn repo(&mut self, url: &str, files: &[(&str, String)]) -> PathBuf {
        let name = url.trim_start_matches("https://").replace(['/', '.'], "-");
        let name = name.as_str();
        let bare = self.remote(url);
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let work = self.base.join("work").join(name);
        for (path, text) in files {
            write(&work, path, text);
        }
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "first"]);
        git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        self.index.remotes.stand_in(url, &bare);
        work
    }

    /// The bare repository that stands in for `url`.
    fn remote(&self, url: &str) -> PathBuf {
        let name = url.trim_start_matches("https://").replace(['/', '.'], "-");
        self.base.join("remotes").join(format!("{name}.git"))
    }

    /// Tags the head of `work` and pushes the tag; its commit.
    fn tag(&self, work: &Path, tag: &str) -> String {
        git(work, &["tag", tag]);
        git(work, &["push", "-q", "origin", &format!("refs/tags/{tag}")]);
        git(work, &["rev-parse", "HEAD"])
    }

    /// Lists `id` at `url` in the official index with `rows`.
    fn publish(&self, id: &str, url: &str, rows: Vec<DerivedRelease>) {
        let releases: String = rows
            .iter()
            .map(|row| format!("  {{\n    tag = \"{}\",\n  }},\n", row.tag))
            .collect();
        write(
            &self.official,
            &format!("vendors/{id}.toml"),
            &format!(
                "schema = 1\nid = \"{id}\"\nurl = \"{url}\"\nowners = [\n  \"someone\",\n]\nreleases = [\n{releases}]\n"
            ),
        );
        let derived = Derived {
            schema: 1,
            id: id.to_string(),
            releases: rows,
        };
        write(
            &self.official,
            &format!("derived/{id}.toml"),
            &derived.render().unwrap(),
        );
        git(&self.official, &["add", "-A"]);
        git(&self.official, &["commit", "-q", "-m", id]);
        git(
            &self.official,
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        );
    }

    /// The lunar repository: root vendor `lunar` with feature `core/a`
    /// and member `lunar-oem` (whose `requires` is `member_requires`),
    /// released as v1 and listed in the index; its clone and commit.
    fn lunar(&mut self, member_requires: &str) -> (PathBuf, String) {
        let deps = if member_requires.is_empty() {
            String::new()
        } else {
            format!("requires = [{{ id = \"{member_requires}\", features = false }}]\n")
        };
        let work = self.repo(
            LUNAR_URL,
            &[
                (
                    "vendor.toml",
                    "schema = 1\nid = \"lunar\"\nname = \"L\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"oems/oem\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n".to_string(),
                ),
                (
                    "oems/oem/vendor.toml",
                    format!("schema = 1\nid = \"lunar-oem\"\nname = \"O\"\nnamespace = \"oems/oem\"\nvisibility = \"public\"\nbranches = [\"*\"]\n{deps}\n[license]\nspdx = \"GPL-2.0-only\"\n"),
                ),
                ("core/a/manifest.toml", FEATURE.to_string()),
            ],
        );
        let commit = self.tag(&work, "v1");
        let mut lunar = row("v1", &commit, Kind::Features);
        lunar.members = vec![DerivedMember {
            id: "lunar-oem".to_string(),
            namespace: "oems/oem".to_string(),
            requires: if member_requires.is_empty() {
                Vec::new()
            } else {
                vec![plugins_dep(member_requires)]
            },
        }];
        self.publish("lunar", LUNAR_URL, vec![lunar]);
        (work, commit)
    }

    /// A vendor without features `id` at `url` that requires
    /// `requires` (a vendor with features), with one plugin, released as
    /// v1 and listed in the index (Rust when `rust`).
    fn plugins(&mut self, id: &str, url: &str, requires: &str, rust: bool) -> (PathBuf, String) {
        let requires_line = if requires.is_empty() {
            String::new()
        } else {
            format!("requires = [\"{requires}\"]\n")
        };
        let plugin = format!("{id}-probe");
        let work = self.repo(
            url,
            &[
                (
                    "vendor.toml",
                    plugins_vendor_toml(id, &requires_line, &format!("p/{plugin}")),
                ),
                (&format!("p/{plugin}/plugin.toml"), plugin_toml(&plugin)),
                (&format!("p/{plugin}/run.sh"), "#!/bin/sh\n".to_string()),
            ],
        );
        let commit = self.tag(&work, "v1");
        let mut release = row("v1", &commit, Kind::Plugins);
        if !requires.is_empty() {
            release.requires = vec![VendorDep::Hard(requires.to_string())];
        }
        let entry = if rust {
            EntryKind::Cargo
        } else {
            EntryKind::Exec
        };
        release.plugins = vec![derived_plugin(&plugin, entry)];
        self.publish(id, url, vec![release]);
        (work, commit)
    }

    fn project(&self) -> Project {
        Project::load_without_lunar_vendor(&self.root).unwrap()
    }

    fn add_options(
        &self,
        options: &AddOptions,
        confirmer: Option<&dyn Confirmer>,
    ) -> anyhow::Result<AddReport> {
        let sources = Sources {
            cache: Cache::at(self.index.dir.join("cache/lunar/index")),
            remotes: &self.index.remotes,
        };
        add_with(&self.project(), &self.home, options, confirmer, &sources)
    }

    fn add(&self, args: &[&str], confirmer: Option<&dyn Confirmer>) -> anyhow::Result<AddReport> {
        let options = AddOptions {
            requests: args.iter().map(|a| AddRequest::parse(a).unwrap()).collect(),
            ..AddOptions::default()
        };
        self.add_options(&options, confirmer)
    }

    fn text(&self, file: &str) -> Option<String> {
        fs::read_to_string(self.root.join(file)).ok()
    }

    /// lunar.toml, lunar.lock and trust.toml.
    fn files(&self) -> [Option<String>; 3] {
        ["lunar.toml", "lunar.lock", "trust.toml"].map(|f| self.text(f))
    }

    /// Runs each `lunar trust add` command of `next`.
    fn run_trust_commands(&self, next: &[String]) {
        let mut trust = Trust::load(&self.root).unwrap();
        for command in next {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert_eq!(words[..3], ["lunar", "trust", "add"], "{command}");
            let url = words[3].trim_matches('\'');
            let mut flags = words[4..].iter().copied();
            let mut level = None;
            let mut features = false;
            while let Some(flag) = flags.next() {
                match (flag, flags.clone().next()) {
                    ("--plugins", Some("sandbox")) => {
                        level = Some(PluginLevel::Sandbox);
                        flags.next();
                    }
                    ("--features", _) => features = true,
                    (other, _) => panic!("{other}"),
                }
            }
            trust.add(url, level);
            if features {
                trust.add_features(url);
            }
        }
        trust.save(&self.root).unwrap();
    }

    /// Trusts `url` up to sandbox plugins; the URL of the lunar
    /// repository, which puts code into the kernel build, with features.
    fn trust(&self, url: &str) {
        let mut trust = Trust::load(&self.root).unwrap();
        let normalized = crate::config::trust::normalize(url).unwrap();
        trust.add(&normalized, Some(PluginLevel::Sandbox));
        if url == LUNAR_URL {
            trust.add_features(&normalized);
        }
        trust.save(&self.root).unwrap();
    }

    /// `lunar vendor lock` changes nothing.
    fn lock_unchanged(&self) {
        let before = self.text("lunar.lock");
        let project = Project::load(&self.root).unwrap();
        crate::build::vendor_index::with_cache(&self.base.join("no-cache"), || {
            vendor::lock_with(&project, &self.home, None, &self.index.remotes)
        })
        .unwrap();
        assert_eq!(self.text("lunar.lock"), before);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = remove_tree(&self.base);
        let _ = remove_tree(&self.index.dir);
    }
}

fn code(err: &anyhow::Error) -> &'static str {
    error_report(err).code
}

fn head(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_new_project_adds_lunar_then_its_plugins_after_a_yes() {
    let mut world = World::new("init");
    let (_, lunar) = world.lunar("");
    let (_, plugins) = world.plugins("lunar-plugins", PLUGINS_URL, "lunar", true);
    let yes = Answer::new(true);
    let report = world.add(&["lunar"], Some(&yes)).unwrap();
    assert_eq!(report.written, ["trust.toml", "lunar.lock", "lunar.toml"]);
    assert!(report.next.is_empty(), "{:?}", report.next);
    let added = &report.vendors[0];
    assert_eq!(
        (added.id.as_str(), added.local.as_str()),
        ("lunar", "../vendor")
    );
    assert!(added.created && added.requested);
    let shown = yes.shown.lock().unwrap().clone();
    assert!(
        shown.contains("add vendor lunar (features, asked for)"),
        "{shown}"
    );
    // The clone is new, checked out at the release.
    let clone = world.base.join("vendor");
    assert_eq!(head(&clone), lunar);
    assert!(clone.join("core/a/manifest.toml").is_file());
    let toml = world.text("lunar.toml").unwrap();
    assert!(
        toml.contains("vendor = [\n  {\n    id = \"lunar\",\n    local = \"../vendor\",\n    tag = \"v1\",\n    url = \"https://github.com/lunar-example/vendor\",\n  },\n]\n"),
        "{toml}"
    );
    // The comments of the template stay.
    assert!(toml.starts_with("# Project settings"), "{toml}");
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar);
    assert_eq!(lock.vendor("lunar").unwrap().tag.as_deref(), Some("v1"));
    let trust = Trust::load(&world.root).unwrap();
    assert!(trust.is_trusted(LUNAR_URL));
    world.lock_unchanged();

    let report = world.add(&["lunar-plugins"], Some(&yes)).unwrap();
    assert_eq!(report.next, ["lunar plugin fetch"]);
    let shown = yes.shown.lock().unwrap().clone();
    assert!(
        shown.contains("; plugins up to sandbox, as index lunar lists them\n"),
        "{shown}"
    );
    assert_eq!(head(&world.base.join("lunar-plugins")), plugins);
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar-plugins").unwrap().commit, plugins);
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar);
    assert!(lock.plugin("lunar-plugins-probe").is_some());
    world.lock_unchanged();
    // A project that loads as every command loads it.
    let project = Project::load(&world.root).unwrap();
    let trust = Trust::load(&world.root).unwrap();
    crate::config::trust::check(&project, &lock, &trust).unwrap();
}

#[test]
fn without_a_terminal_nothing_is_written_until_the_printed_commands_ran() {
    let mut world = World::new("refused");
    world.lunar("");
    let before = world.files();
    let refused = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&refused), "trust.unconfirmed", "{refused:#}");
    assert!(
        format!("{refused:#}").contains("nothing was written"),
        "{refused:#}"
    );
    assert_eq!(world.files(), before);
    // A no writes nothing either.
    let no = Answer::new(false);
    let err = world.add(&["lunar"], Some(&no)).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert_eq!(world.files(), before);
    // The clone holds the objects and the tag, and no working tree.
    let clone = world.base.join("vendor");
    assert!(clone.join(".git").is_dir());
    assert!(!clone.join("vendor.toml").exists());
    // The commands printed without a terminal, then the rerun: it finds
    // the clone, leaves its working tree alone and prints the checkout.
    world.run_trust_commands(&error_report(&refused).next);
    let report = world.add(&["lunar"], None).unwrap();
    assert!(!report.vendors[0].created);
    assert!(!clone.join("vendor.toml").exists());
    assert_eq!(report.next.len(), 1, "{:?}", report.next);
    assert!(
        report.next[0].starts_with("git -C '")
            && report.next[0].ends_with(&format!("checkout --detach {}", report.vendors[0].commit)),
        "{:?}",
        report.next
    );
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
}

#[test]
fn a_tag_that_is_not_the_indexed_commit_writes_nothing() {
    let mut world = World::new("mismatch");
    let (work, _) = world.lunar("");
    // The remote tag moves after the index pinned it.
    write(&work, "core/a/more.c", "x\n");
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "more"]);
    git(&work, &["tag", "-f", "v1"]);
    git(
        &work,
        &[
            "push",
            "-q",
            "-f",
            "origin",
            "HEAD:refs/heads/main",
            "refs/tags/v1",
        ],
    );
    world.trust(LUNAR_URL);
    let before = world.files();
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("but index lunar pins release v1 of lunar to commit"),
        "{err:#}"
    );
    // The remote tag moved: no local tag is to blame.
    let hint = error_report(&err).hint.unwrap_or_default();
    assert!(
        hint.contains("remote tag") && !hint.contains("local tag"),
        "{hint}"
    );
    assert_eq!(world.files(), before);
}

#[test]
fn a_local_tag_elsewhere_is_never_replaced() {
    let mut world = World::new("local-tag");
    world.lunar("");
    world.trust(LUNAR_URL);
    // The clone exists, with a tag v1 of its own.
    let clone = world.base.join("vendor");
    write(&clone, "mine.txt", "mine\n");
    git(&clone, &["init", "-q", "-b", "main"]);
    git(&clone, &["remote", "add", "origin", LUNAR_URL]);
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "mine"]);
    git(&clone, &["tag", "v1"]);
    let mine = head(&clone);
    let before = world.files();
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("the local tag is not replaced"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1"]), mine);
    // A clone of another origin is refused before anything is fetched.
    git(
        &clone,
        &["remote", "set-url", "origin", "https://example.com/other"],
    );
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
}

#[test]
fn adding_a_vendor_without_features_keeps_the_lunar_row() {
    let mut world = World::new("main-moved");
    let (_, lunar) = world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    // main of the local lunar clone moves ahead.
    let clone = world.base.join("vendor");
    git(&clone, &["checkout", "-q", "-b", "main"]);
    write(&clone, "core/a/new.c", "x\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "ahead"]);
    let row = Lock::load(&world.root).unwrap().vendor("lunar").cloned();
    world.add(&["lunar-plugins"], None).unwrap();
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").cloned(), row);
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar);
}

#[test]
fn hard_requires_add_vendors_without_features_by_kind() {
    let mut world = World::new("closure");
    // A member of lunar requires tools; extras requires the member.
    world.lunar("tools");
    let (_, tools) = world.plugins("tools", TOOLS_URL, "lunar", false);
    let extras = "https://github.com/lunar-example/extras";
    world.plugins("extras", extras, "lunar-oem", false);
    for url in [LUNAR_URL, TOOLS_URL, extras] {
        world.trust(url);
    }
    let report = world.add(&["lunar", "extras"], None).unwrap();
    let ids: Vec<(&str, bool)> = report
        .vendors
        .iter()
        .map(|v| (v.id.as_str(), v.requested))
        .collect();
    assert_eq!(ids, [("lunar", true), ("extras", true), ("tools", false)]);
    let toml = world.text("lunar.toml").unwrap();
    assert!(toml.contains("id = \"tools\""), "{toml}");
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("tools").unwrap().commit, tools);
    world.lock_unchanged();
}

#[test]
fn a_requirement_of_the_wrong_kind_or_missing_does_nothing() {
    let mut world = World::new("wrong-kind");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    // tools names a vendor without features as a vendor with features.
    world.plugins("tools", TOOLS_URL, "lunar-plugins", false);
    let before = world.files();
    let err = world.add(&["tools"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.dependency_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("a vendor without features"),
        "{err:#}"
    );
    // A vendor that nothing has.
    let other = "https://github.com/lunar-example/other";
    world.plugins("other", other, "nothing", false);
    let err = world.add(&["other"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.dependency_invalid", "{err:#}");
    assert_eq!(world.files(), before);
    assert!(!world.base.join("tools").exists() && !world.base.join("other").exists());
}

/// The files of the repository with features acme in the root namespace
/// `namespace`: root vendor `acme` and its member `acme-sub` (in
/// `<namespace>/sub`), both hard-requiring lunar, and the feature
/// `<namespace>/d`.
fn acme_files(namespace: &str) -> Vec<(String, String)> {
    vec![
        (
            "vendor.toml".to_string(),
            format!(
                "schema = 1\nid = \"acme\"\nname = \"A\"\nnamespace = \"{namespace}\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nmembers = [\"{namespace}/sub\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
            ),
        ),
        (
            format!("{namespace}/sub/vendor.toml"),
            format!(
                "schema = 1\nid = \"acme-sub\"\nname = \"S\"\nnamespace = \"{namespace}/sub\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
            ),
        ),
        (format!("{namespace}/d/manifest.toml"), FEATURE.to_string()),
    ]
}

/// The index row of release `tag` (commit `commit`) of acme in the root
/// namespace `namespace` ([`acme_files`]).
fn acme_row(tag: &str, commit: &str, namespace: &str) -> DerivedRelease {
    let mut release = row(tag, commit, Kind::Features);
    release.namespace = Some(namespace.to_string());
    release.requires = vec![VendorDep::Hard("lunar".to_string())];
    release.members = vec![DerivedMember {
        id: "acme-sub".to_string(),
        namespace: format!("{namespace}/sub"),
        requires: vec![VendorDep::Hard("lunar".to_string())],
    }];
    release
}

impl World {
    /// acme ([`acme_files`]) at `ACME_FEATURES_URL`, released as v1 and
    /// listed in the index; its clone and commit.
    fn acme(&mut self, namespace: &str) -> (PathBuf, String) {
        let files = acme_files(namespace);
        let files: Vec<(&str, String)> =
            files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        let work = self.repo(ACME_FEATURES_URL, &files);
        let commit = self.tag(&work, "v1");
        self.publish(
            "acme",
            ACME_FEATURES_URL,
            vec![acme_row("v1", &commit, namespace)],
        );
        (work, commit)
    }

    /// A project that lists lunar, added from the index, and the index
    /// that also lists acme in namespace acme ([`World::acme`]).
    /// The clone of acme and its commit come with it.
    fn with_lunar_and_acme(name: &str) -> (Self, PathBuf, String) {
        let mut world = Self::new(name);
        world.lunar("");
        let (work, acme) = world.acme("acme");
        world.trust(LUNAR_URL);
        world.add(&["lunar"], None).unwrap();
        (world, work, acme)
    }
}

/// A world whose project locks lunar and the repository with features
/// acme (namespace acme, URL `ACME_FEATURES_URL`), both trusted with
/// features.
fn locked_acme(name: &str) -> World {
    let mut world = World::new(name);
    world.lunar("");
    // acme: a repository with features in namespace acme.
    let acme_url = ACME_FEATURES_URL;
    let work = world.repo(
        acme_url,
        &[
            (
                "vendor.toml",
                "schema = 1\nid = \"acme\"\nname = \"A\"\nnamespace = \"acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n".to_string(),
            ),
            ("acme/d/manifest.toml", FEATURE.to_string()),
        ],
    );
    world.tag(&work, "v1");
    let yes = Answer::new(true);
    world.add(&["lunar"], Some(&yes)).unwrap();
    // Written by hand and locked, as a project has it that does not take
    // acme from an index.
    let toml = world.text("lunar.toml").unwrap().replace(
        "vendor = [\n  {\n    id = \"lunar\"",
        &format!(
            "vendor = [\n  {{\n    id = \"acme\",\n    local = \"../work/github-com-acme-example-acme\",\n    tag = \"v1\",\n    url = \"{acme_url}\",\n  }},\n  {{\n    id = \"lunar\""
        ),
    );
    fs::write(world.root.join("lunar.toml"), toml).unwrap();
    let mut trust = Trust::load(&world.root).unwrap();
    let normalized = crate::config::trust::normalize(acme_url).unwrap();
    trust.add(&normalized, Some(PluginLevel::Sandbox));
    trust.add_features(&normalized);
    trust.save(&world.root).unwrap();
    let project = Project::load(&world.root).unwrap();
    vendor::lock_with(&project, &world.home, Some(&yes), &world.index.remotes).unwrap();
    assert!(Lock::load(&world.root).unwrap().vendor("acme").is_some());
    world
}

const ACME_FEATURES_URL: &str = "https://github.com/acme-example/acme";

#[test]
fn a_vendor_of_another_locked_repository_with_features_is_loaded() {
    let mut world = locked_acme("loaded-elsewhere");
    // A vendor without features that requires the locked acme.
    let tools_url = "https://github.com/acme-example/acme-tools";
    world.plugins("acme-tools", tools_url, "acme", false);
    let yes = Answer::new(true);
    let report = world.add(&["acme-tools"], Some(&yes)).unwrap();
    assert_eq!(report.vendors[0].id, "acme-tools");
    let lock = Lock::load(&world.root).unwrap();
    assert!(lock.vendor("acme-tools").is_some());
}

#[test]
fn another_locked_repository_is_read_only_with_features_trust() {
    let mut world = locked_acme("loaded-untrusted");
    let mut trust = Trust::load(&world.root).unwrap();
    let normalized = crate::config::trust::normalize(ACME_FEATURES_URL).unwrap();
    for entry in trust.trusted.iter_mut().filter(|e| e.url == normalized) {
        entry.features = false;
    }
    trust.save(&world.root).unwrap();
    let tools_url = "https://github.com/acme-example/acme-tools";
    world.plugins("acme-tools", tools_url, "acme", false);
    let before = world.files();
    let yes = Answer::new(true);
    let err = world.add(&["acme-tools"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(format!("{err:#}").contains("vendor acme"), "{err:#}");
    assert_eq!(world.files(), before);
}

/// A repository with features other than lunar joins a project that
/// lists lunar: the trust gate asks for `features = true` for its URL,
/// and lunar's row stays.
#[test]
fn a_repository_with_features_is_added_after_a_yes() {
    let (world, _, acme) = World::with_lunar_and_acme("acme-add");
    let lunar = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .unwrap()
        .clone();
    let yes = Answer::new(true);
    let report = world.add(&["acme"], Some(&yes)).unwrap();
    assert_eq!(report.written, ["trust.toml", "lunar.lock", "lunar.toml"]);
    assert_eq!(report.vendors[0].id, "acme");
    let shown = yes.shown.lock().unwrap().clone();
    assert!(
        shown.contains("add vendor acme (features, asked for)"),
        "{shown}"
    );
    assert!(
        shown.contains("github.com/acme-example/acme puts code into the kernel build\n"),
        "{shown}"
    );
    assert!(
        Trust::load(&world.root)
            .unwrap()
            .has_features(ACME_FEATURES_URL)
    );
    let lock = Lock::load(&world.root).unwrap();
    let ids: Vec<&str> = lock.vendors.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&"lunar") && ids.contains(&"acme"), "{ids:?}");
    assert_eq!(lock.vendor("lunar"), Some(&lunar));
    let row = lock.vendor("acme").unwrap();
    assert_eq!(
        (row.commit.as_str(), row.tag.as_deref()),
        (acme.as_str(), Some("v1"))
    );
    let toml = world.text("lunar.toml").unwrap();
    assert!(
        toml.contains(&format!(
            "  {{\n    id = \"acme\",\n    local = \"../acme\",\n    tag = \"v1\",\n    url = \"{ACME_FEATURES_URL}\",\n  }},\n"
        )),
        "{toml}"
    );
    assert_eq!(head(&world.base.join("acme")), acme);
    world.lock_unchanged();
}

/// Without a terminal, a repository with features is refused with the
/// commands that confirm its URL; lunar.toml, lunar.lock and trust.toml
/// stay as they were (the imported tag may stay in the new clone), and
/// the same command after those commands adds it.
#[test]
fn a_repository_with_features_without_a_terminal_needs_the_printed_commands() {
    let (world, _, acme) = World::with_lunar_and_acme("acme-refused");
    let [toml, lock, trust] = world.files();
    let refused = world.add(&["acme"], None).unwrap_err();
    assert_eq!(code(&refused), "trust.unconfirmed", "{refused:#}");
    assert!(
        format!("{refused:#}").contains("nothing was written"),
        "{refused:#}"
    );
    assert_eq!(world.text("lunar.toml"), toml);
    assert_eq!(world.text("lunar.lock"), lock);
    assert_eq!(world.text("trust.toml"), trust);
    let next = error_report(&refused).next;
    assert!(
        next.iter().any(
            |n| n.starts_with("lunar trust add 'github.com/acme-example/acme' ")
                && n.ends_with(" --features")
        ),
        "{next:?}"
    );
    // The imported release is in the clone, without a working tree.
    let clone = world.base.join("acme");
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1^{commit}"]), acme);
    assert!(!clone.join("vendor.toml").exists());
    world.run_trust_commands(&next);
    let report = world.add(&["acme"], None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("acme")
            .unwrap()
            .commit,
        acme
    );
    world.lock_unchanged();
}

/// A URL that trust.toml has for its plugins but without `features`: the
/// gate asks once, and a yes adds only `features = true` for it.
#[test]
fn a_trusted_url_without_the_flag_is_asked_for_features_only() {
    let (world, _, _) = World::with_lunar_and_acme("acme-flag");
    world.trust(ACME_FEATURES_URL);
    let mut expected = Trust::load(&world.root).unwrap();
    assert!(!expected.has_features(ACME_FEATURES_URL));
    expected.add_features(&crate::config::trust::normalize(ACME_FEATURES_URL).unwrap());
    let yes = Answer::new(true);
    world.add(&["acme"], Some(&yes)).unwrap();
    let shown = yes.shown.lock().unwrap().clone();
    assert_eq!(
        shown
            .matches("\ngithub.com/acme-example/acme puts code into the kernel build\n")
            .count(),
        1,
        "{shown}"
    );
    assert_eq!(Trust::load(&world.root).unwrap(), expected);
}

/// The composition of `vendor lock` refuses acme in a root namespace
/// that is a top-level directory of lunar's repository: nothing is
/// written (the imported release may stay in the clone).
#[test]
fn a_repository_with_features_that_does_not_compose_writes_nothing() {
    let mut world = World::new("acme-core");
    world.lunar("");
    world.acme("core");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let before = world.files();
    let yes = Answer::new(true);
    let err = world.add(&["acme"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "vendor.namespace_conflict", "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("has the root namespace core, a top-level entry of repository lunar"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
}

#[test]
fn listed_vendors_kinds_and_directories_are_each_reported() {
    let mut world = World::new("clashes");
    world.lunar("");
    world.trust(LUNAR_URL);
    // A project without lunar adds lunar first.
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.acme("acme");
    let before = world.files();
    for args in [&["lunar-plugins"][..], &["acme"]] {
        let err = world.add(args, None).unwrap_err();
        assert_eq!(code(&err), "cli.argument_invalid");
        assert!(
            format!("{err:#}")
                .contains("add the vendor with features first: lunar vendor add lunar"),
            "{err:#}"
        );
    }
    // A second repository with features joins a project that lists lunar
    // already, not one that adds it in the same command.
    let err = world.add(&["lunar", "acme"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("add lunar first: lunar vendor add lunar, then lunar vendor add acme"),
        "{err:#}"
    );
    assert_eq!(error_report(&err).next, ["lunar vendor add lunar"]);
    assert_eq!(world.files(), before);
    assert!(!world.base.join("vendor").exists() && !world.base.join("acme").exists());
    world.add(&["lunar"], None).unwrap();
    // Listed by URL under another ID.
    let toml = world.text("lunar.toml").unwrap();
    world.plugins("tools", TOOLS_URL, "", false);
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(
            "\nvendor = [\n",
            &format!("\nvendor = [\n  {{\n    id = \"mine\",\n    local = \"../mine\",\n    url = \"{TOOLS_URL}\",\n  }},\n\n"),
        ),
    )
    .unwrap();
    let err = world.add(&["tools"], None).unwrap_err();
    assert!(
        format!("{err:#}").contains("already listed as mine"),
        "{err:#}"
    );
    // Without a tag `lunar vendor update` leaves it alone: not offered,
    // and nothing is left to lock.
    let report = error_report(&err);
    assert_eq!(report.next, ["lunar vendor show"]);
    assert!(
        report.hint.as_deref().unwrap().contains("has no tag"),
        "{report:?}"
    );
    // With a tag: update, to the release that was asked for.
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(
            "\nvendor = [\n",
            &format!("\nvendor = [\n  {{\n    id = \"mine\",\n    local = \"../mine\",\n    tag = \"v1\",\n    url = \"{TOOLS_URL}\",\n  }},\n\n"),
        ),
    )
    .unwrap();
    let err = world.add(&["tools@v1"], None).unwrap_err();
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor update mine --tag v1"]
    );
    // Listed by ID from another URL.
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(
            "\nvendor = [\n",
            "\nvendor = [\n  {\n    id = \"lunar-plugins\",\n    local = \"../mine\",\n    url = \"https://example.com/mine\",\n  },\n\n",
        ),
    )
    .unwrap();
    let err = world.add(&["lunar-plugins"], None).unwrap_err();
    assert!(
        format!("{err:#}").contains("lists vendor lunar-plugins from https://example.com/mine"),
        "{err:#}"
    );
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor remove lunar-plugins"]
    );
    // lunar cannot be removed: its url is changed by hand.
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(LUNAR_URL, "https://example.com/lunar-elsewhere"),
    )
    .unwrap();
    let err = world.add(&["lunar"], None).unwrap_err();
    assert!(
        format!("{err:#}").contains("lists vendor lunar from https://example.com/lunar-elsewhere"),
        "{err:#}"
    );
    let report = error_report(&err);
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        !report.next.iter().any(|n| n.contains("vendor remove")),
        "{report:?}"
    );
    let hint = report.hint.as_deref().unwrap();
    assert!(hint.contains("by hand"), "{report:?}");
    // The checked way after the hand edit, not a full relock.
    assert!(
        hint.contains("lunar vendor update lunar --tag"),
        "{report:?}"
    );
    assert!(!hint.contains("lunar vendor lock"), "{report:?}");
    fs::write(world.root.join("lunar.toml"), &toml).unwrap();
    // Two vendors in one directory, and one in a listed vendor's.
    let other_tools = "https://github.com/acme/tools";
    world.plugins("acme-tools", other_tools, "", false);
    let err = world.add(&["tools", "acme-tools"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid");
    assert!(
        format!("{err:#}").contains("the directory of vendor tools"),
        "{err:#}"
    );
    let options = AddOptions {
        requests: vec![AddRequest::parse("tools").unwrap()],
        local: Some("../vendor".to_string()),
        allow_yanked: false,
    };
    let err = world.add_options(&options, None).unwrap_err();
    assert!(
        format!("{err:#}").contains("the directory of vendor lunar"),
        "{err:#}"
    );
    // --local names one clone.
    let options = AddOptions {
        requests: vec![
            AddRequest::parse("tools").unwrap(),
            AddRequest::parse("lunar-plugins").unwrap(),
        ],
        local: Some("../x".to_string()),
        allow_yanked: false,
    };
    let err = world.add_options(&options, None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid");
}

#[test]
fn an_edit_that_would_drop_a_comment_stops_before_the_fetch() {
    let mut world = World::new("comment");
    world.lunar("");
    world.trust(LUNAR_URL);
    let before = world.files();
    let err = with_fault(Fault::Edit, || world.add(&["lunar"], None)).unwrap_err();
    assert_eq!(code(&err), "config.edit_refused", "{err:#}");
    // Nothing exists to lock: the way out is the same command again.
    let report = error_report(&err);
    assert!(
        report
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("move the comment out of the vendor entries")
                && h.ends_with("then run the same command again")),
        "{:?}",
        report.hint
    );
    assert_eq!(report.next, ["lunar vendor add"]);
    let text = format!("{err:#}");
    assert!(text.contains("nothing was fetched"), "{text}");
    assert!(
        text.contains("vendor = [\n  {\n    id = \"lunar\","),
        "{text}"
    );
    assert_eq!(world.files(), before);
    // Nothing was fetched: no clone, and no temporary repository.
    assert!(!world.base.join("vendor").exists());
}

#[test]
fn each_failure_says_what_was_written_and_how_to_recover() {
    // Before lunar.lock: trust.toml was written; the same command again.
    let mut world = World::new("fault-lock");
    world.lunar("");
    let yes = Answer::new(true);
    let err = with_fault(Fault::BeforeLock, || world.add(&["lunar"], Some(&yes))).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    let text = format!("{err:#}");
    assert!(
        text.contains("trust.toml written; lunar.lock and lunar.toml not written"),
        "{text}"
    );
    assert_eq!(world.text("lunar.lock"), None);
    // features = true waits for lunar.lock, which was not written: the
    // same command without a terminal now needs it, and asks in one.
    let trust = Trust::load(&world.root).unwrap();
    assert!(trust.is_trusted(LUNAR_URL) && !trust.has_features(LUNAR_URL));
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    let report = world.add(&["lunar"], Some(&yes)).unwrap();
    assert_eq!(report.written, ["trust.toml", "lunar.lock", "lunar.toml"]);
    assert!(Trust::load(&world.root).unwrap().has_features(LUNAR_URL));
    world.lock_unchanged();
    drop(world);

    // After lunar.lock, at features = true: the rest is written, and the
    // command that adds the flag is next.
    let mut world = World::new("fault-features");
    world.lunar("");
    world.trust(LUNAR_URL);
    without_features(&world);
    // trust.toml cannot be replaced: its staging path is a directory.
    fs::create_dir(world.root.join("trust.toml.new")).unwrap();
    let err = world.add(&["lunar"], Some(&yes)).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.incomplete", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/lunar-example/vendor' --features"]
    );
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "lunar.lock and lunar.toml written; trust.toml (features = true) not written"
        ),
        "{text}"
    );
    assert!(!Trust::load(&world.root).unwrap().has_features(LUNAR_URL));
    assert!(Lock::load(&world.root).unwrap().vendor("lunar").is_some());
    // As `next` says: the locked commit is on main, and the flag is added.
    fs::remove_dir(world.root.join("trust.toml.new")).unwrap();
    let checked = vendor::features_checked_with(
        &world.project(),
        &world.home,
        "github.com/lunar-example/vendor",
        &world.index.remotes,
    )
    .unwrap();
    assert_eq!(checked.commits.len(), 1);
    world.trust(LUNAR_URL);
    world.lock_unchanged();
    drop(world);

    // Before lunar.toml: the entries to write by hand, then `vendor lock`.
    let mut world = World::new("fault-toml");
    world.lunar("");
    world.trust(LUNAR_URL);
    let toml = world.text("lunar.toml").unwrap();
    let err = with_fault(Fault::BeforeToml, || world.add(&["lunar"], None)).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    // The new clone holds the imported objects only: its checkout first.
    let next = error_report(&err).next;
    assert_eq!(next.len(), 2, "{next:?}");
    assert!(next[0].contains(" checkout --detach "), "{next:?}");
    assert_eq!(next[1], "lunar vendor show");
    let text = format!("{err:#}");
    assert!(
        text.contains("check the vendors with `lunar vendor show`"),
        "{text}"
    );
    assert!(
        text.contains("lunar.lock written; lunar.toml not written"),
        "{text}"
    );
    assert_eq!(world.text("lunar.toml").unwrap(), toml);
    let start = text.find("vendor = [\n").unwrap();
    let block = &text[start..start + text[start..].find("]\n").unwrap() + 2];
    fs::write(
        world.root.join("lunar.toml"),
        toml.replacen("[release]", &format!("{block}\n[release]"), 1),
    )
    .unwrap();
    // The clone was created: check it out as `next` says.
    let clone = world.base.join("vendor");
    let commit = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .unwrap()
        .commit
        .clone();
    assert!(
        next[0].ends_with(&format!(" checkout --detach {commit}")),
        "{next:?}"
    );
    run_shell(&next[0]);
    assert_eq!(head(&clone), commit);
    world.lock_unchanged();
    drop(world);

    // At the checkout: the command to run.
    let mut world = World::new("fault-checkout");
    let (_, commit) = world.lunar("");
    world.trust(LUNAR_URL);
    let err = with_fault(Fault::Checkout, || world.add(&["lunar"], None)).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    let next = error_report(&err).next;
    assert_eq!(next.len(), 1, "{next:?}");
    assert!(
        next[0].ends_with(&format!("checkout --detach {commit}")),
        "{next:?}"
    );
    let clone = world.base.join("vendor");
    let words: Vec<&str> = next[0].split_whitespace().collect();
    assert_eq!(words[2].trim_matches('\''), clone.display().to_string());
    git(&clone, &["checkout", "-q", "--detach", &commit]);
    assert_eq!(head(&clone), commit);
    world.lock_unchanged();
}

/// When lunar.lock is written but `features = true` is not, and another
/// step fails too or leaves commands to run, `next` keeps every command:
/// the ones that add the flag first.
#[test]
fn a_flag_left_unwritten_keeps_every_other_command() {
    const GRANT: &str = "lunar trust add 'github.com/lunar-example/vendor' --features";
    let yes = Answer::new(true);
    // The checkout of the new clone fails too.
    let mut world = World::new("features-checkout");
    let (_, commit) = world.lunar("");
    world.trust(LUNAR_URL);
    without_features(&world);
    fs::create_dir(world.root.join("trust.toml.new")).unwrap();
    let err = with_fault(Fault::Checkout, || world.add(&["lunar"], Some(&yes))).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.incomplete", "{err:#}");
    assert_eq!(report.next.len(), 2, "{:?}", report.next);
    assert_eq!(report.next[0], GRANT);
    assert!(
        report.next[1].ends_with(&format!("checkout --detach {commit}")),
        "{:?}",
        report.next
    );
    let text = format!("{err:#}");
    assert!(
        text.starts_with(&format!(
            "lunar.lock, lunar.toml were written, but trust.toml (features = true) was not, and a \
             new clone could not be checked out; run:\n  {GRANT}\n  {}",
            report.next[1]
        )),
        "{text}"
    );
    assert!(text.contains("could not be added to trust.toml"), "{text}");
    drop(world);
    // lunar.toml fails to be written too.
    let mut world = World::new("features-toml");
    world.lunar("");
    world.trust(LUNAR_URL);
    without_features(&world);
    fs::create_dir(world.root.join("trust.toml.new")).unwrap();
    let err = with_fault(Fault::BeforeToml, || world.add(&["lunar"], Some(&yes))).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.incomplete", "{err:#}");
    assert_eq!(report.next.len(), 3, "{:?}", report.next);
    assert_eq!(report.next[0], GRANT);
    assert!(
        report.next[1].contains(" checkout --detach "),
        "{:?}",
        report.next
    );
    assert_eq!(report.next[2], "lunar vendor show");
    assert!(
        format!("{err:#}").contains(
            "lunar.lock written; lunar.toml and trust.toml (features = true) not written"
        ),
        "{err:#}"
    );
}

/// Runs `command`, a command that lunar printed, in a shell.
fn run_shell(command: &str) {
    let status = std::process::Command::new("sh")
        .args(["-c", command])
        .status()
        .unwrap();
    assert!(status.success(), "{command}");
}

/// trust.toml without `features = true`, as in a project from before
/// the flag.
fn without_features(world: &World) {
    let mut trust = Trust::load(&world.root).unwrap();
    for entry in &mut trust.trusted {
        entry.features = false;
    }
    trust.save(&world.root).unwrap();
}

/// `features = true` is added only once lunar.lock is in place: a lock
/// that fails to be written leaves the old commit, which nothing checked,
/// without the flag; a flag that fails to be written after the lock is
/// `vendor.incomplete`, and the next `vendor lock` asks for it again,
/// though the lock does not change, once it checked the commit.
#[test]
fn features_are_added_only_after_the_lock_is_written() {
    let mut world = World::new("features-order");
    untagged_lunar_ahead(&mut world);
    // The lock names a commit that only the local clone has (side), main
    // is pushed, and trust.toml has no flag yet.
    let clone = world.base.join("vendor");
    git(&clone, &["checkout", "-q", "-b", "side"]);
    write(&clone, "core/a/side.c", "x\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "side"]);
    let side = head(&clone);
    git(&clone, &["checkout", "-q", "main"]);
    let main = head(&clone);
    let remote = world.remote(LUNAR_URL);
    git(
        &clone,
        &[
            "push",
            "-q",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    let locked = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .unwrap()
        .commit
        .clone();
    let text = world.text("lunar.lock").unwrap().replace(&locked, &side);
    fs::write(world.root.join("lunar.lock"), &text).unwrap();
    without_features(&world);
    let trust_before = world.text("trust.toml");
    let project = Project::load_without_lunar_vendor(&world.root).unwrap();
    let tmp = world.home.tmp_dir().unwrap();
    let candidate =
        vendor::lock_candidate(&project, &tmp, &vendor::LockMode::All, &world.index.remotes)
            .unwrap();
    // A yes, then the lock fails to be written: trust.toml as it was.
    let yes = Answer::new(true);
    vendor::save_candidate(&world.root, &candidate, Some(&yes), &mut || {
        anyhow::bail!("injected")
    })
    .unwrap_err();
    assert!(
        yes.shown
            .lock()
            .unwrap()
            .contains("puts code into the kernel build")
    );
    assert_eq!(world.text("trust.toml"), trust_before);
    assert_eq!(world.text("lunar.lock").unwrap(), text);
    // The lock is written, trust.toml cannot be: `vendor.incomplete`, with
    // the command that adds the flag.
    fs::create_dir(world.root.join("trust.toml.new")).unwrap();
    let err =
        vendor::lock_with(&project, &world.home, Some(&yes), &world.index.remotes).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.incomplete", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/lunar-example/vendor' --features"]
    );
    assert!(
        format!("{err:#}").contains("lunar.lock written; trust.toml (features = true) not written"),
        "{err:#}"
    );
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar")
            .unwrap()
            .commit,
        main
    );
    assert_eq!(world.text("trust.toml"), trust_before);
    fs::remove_dir(world.root.join("trust.toml.new")).unwrap();
    // The lock stays as it is now, and `vendor lock` still asks for the
    // flag, after it checked the commit.
    let written = world.text("lunar.lock");
    let yes = Answer::new(true);
    vendor::lock_with(&project, &world.home, Some(&yes), &world.index.remotes).unwrap();
    assert!(
        yes.shown
            .lock()
            .unwrap()
            .contains("puts code into the kernel build")
    );
    assert!(Trust::load(&world.root).unwrap().has_features(LUNAR_URL));
    assert_eq!(world.text("lunar.lock"), written);
}

/// A lock that stays as it is, whose lunar row lacks `features = true`:
/// `vendor lock` checks the locked commit on the main branch of lunar's
/// URL and asks for the flag; without a terminal it is refused.
#[test]
fn an_unchanged_lock_still_asks_for_features_after_checking_the_commit() {
    let mut world = World::new("features-unchanged-lock");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    without_features(&world);
    let before = world.files();
    let project = Project::load_without_lunar_vendor(&world.root).unwrap();
    let lock = |world: &World, confirmer: Option<&dyn Confirmer>| {
        vendor::lock_with(&project, &world.home, confirmer, &world.index.remotes)
    };
    // Without a terminal: refused, with the command.
    let err = lock(&world, None).unwrap_err();
    let report = error_report(&err);
    assert_eq!(
        (report.code, report.exit_code),
        ("trust.unconfirmed", 4),
        "{err:#}"
    );
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/lunar-example/vendor' --features"]
    );
    assert_eq!(world.files(), before);
    // Lunar's URL cannot be reached: refused before anything is asked.
    world
        .index
        .remotes
        .stand_in(LUNAR_URL, &world.base.join("gone.git"));
    let yes = Answer::new(true);
    let err = lock(&world, Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains("of vendor lunar is not on the main branch"),
        "{err:#}"
    );
    assert!(yes.shown.lock().unwrap().is_empty());
    assert_eq!(world.files(), before);
    // `trust add --features` cannot check it either; a working tree is no
    // way out while the URL lacks the flag.
    let hint = |world: &World| {
        let err = vendor::features_checked_with(
            &project,
            &world.home,
            "github.com/lunar-example/vendor",
            &world.index.remotes,
        )
        .unwrap_err();
        error_report(&err).hint.unwrap_or_default()
    };
    assert!(!hint(&world).contains("--vendor-dir"));
    // Reachable: asked, and a yes writes trust.toml only.
    let remote = world.remote(LUNAR_URL);
    world.index.remotes.stand_in(LUNAR_URL, &remote);
    lock(&world, Some(&yes)).unwrap();
    assert!(
        yes.shown
            .lock()
            .unwrap()
            .contains("puts code into the kernel build")
    );
    assert!(Trust::load(&world.root).unwrap().has_features(LUNAR_URL));
    assert_eq!(world.text("lunar.lock"), before[1]);
    // With the flag, a commit that cannot be checked may be built from the
    // working tree.
    world
        .index
        .remotes
        .stand_in(LUNAR_URL, &world.base.join("gone.git"));
    assert!(hint(&world).contains("--vendor-dir"));
}

/// `lunar trust add <url> --features` writes the flag only over the rows
/// that it checked: a lunar.lock that changed meanwhile is refused.
#[test]
fn trust_add_features_needs_the_lock_it_checked() {
    let mut world = World::new("features-recheck");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let project = world.project();
    let url = "github.com/lunar-example/vendor";
    let checked =
        vendor::features_checked_with(&project, &world.home, url, &world.index.remotes).unwrap();
    vendor::features_still_locked(&project, url, &checked).unwrap();
    let text = world.text("lunar.lock").unwrap();
    let commit = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .unwrap()
        .commit
        .clone();
    fs::write(
        world.root.join("lunar.lock"),
        text.replace(&commit, &"0".repeat(40)),
    )
    .unwrap();
    let err = vendor::features_still_locked(&project, url, &checked).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(report.next, [format!("lunar trust add '{url}' --features")]);
    assert!(
        format!("{err:#}").contains(&format!(
            "lunar.lock changed while lunar checked the commits it locks from {url}"
        )),
        "{err:#}"
    );
}

/// A vendor whose kind cannot be read at its locked commit (its
/// vendor.toml does not parse) is read as a repository with features: its
/// URL needs `features = true`.
#[test]
fn an_unreadable_kind_is_read_as_a_repository_with_features() {
    let mut world = World::new("unreadable-kind");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let project = Project::load(&world.root).unwrap();
    let entry = project.config.vendor("lunar-plugins").unwrap().clone();
    let lock = Lock::load(&world.root).unwrap();
    // As locked: a vendor without features, read without the flag.
    vendor::locked_commit_of(&project, &world.home, &lock, &entry).unwrap();
    // A commit of its clone whose vendor.toml does not parse, locked by
    // hand.
    let clone = vendor::entry_dir(&project, &entry);
    git(&clone, &["checkout", "-q", "-b", "broken"]);
    write(&clone, "vendor.toml", "schema = 1\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "broken"]);
    let broken = head(&clone);
    let locked = lock.vendor("lunar-plugins").unwrap().commit.clone();
    let text = world.text("lunar.lock").unwrap().replace(&locked, &broken);
    let lock = Lock::parse(&text).unwrap();
    let err = vendor::locked_commit_of(&project, &world.home, &lock, &entry).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/lunar-example/lunar-plugins' --features"]
    );
    // `vendor show` does not read its vendor.toml either, though the
    // working tree has one that parses.
    git(&clone, &["checkout", "-q", "--detach", &locked]);
    fs::write(world.root.join("lunar.lock"), &text).unwrap();
    let shown = vendor::show(&project, &world.home).unwrap();
    let plugins = shown
        .vendors
        .iter()
        .find(|v| v.id == "lunar-plugins")
        .unwrap();
    assert!(plugins.manifest.is_none(), "{plugins:?}");
    assert!(
        plugins.state.ends_with(
            "trust.toml has no features = true for github.com/lunar-example/lunar-plugins, so its \
             vendor.toml is not read (lunar trust add 'github.com/lunar-example/lunar-plugins' \
             --features)"
        ),
        "{plugins:?}"
    );
}

/// `trust init` gives `features = true` only to the URL of a repository
/// with features whose locked commit is on the main branch of the URL: a
/// vendor whose kind cannot be read, or a commit that cannot be checked,
/// leaves its URL out.
#[test]
fn trust_init_checks_each_repository_with_features_on_main() {
    let mut world = World::new("init-features");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let project = Project::load(&world.root).unwrap();
    let lock = Lock::load(&world.root).unwrap();
    let found = |world: &World| {
        vendor::init_features_with(&project, &world.home, &lock, &world.index.remotes).unwrap()
    };
    let lunar = "github.com/lunar-example/vendor".to_string();
    let plugins = "github.com/lunar-example/lunar-plugins".to_string();
    let all = found(&world);
    assert_eq!(all.granted, [lunar.clone()].into());
    assert!(all.left_out.is_empty(), "{all:?}");
    // Without the clone of the plugins' vendor, its kind cannot be read.
    let entry = project.config.vendor("lunar-plugins").unwrap();
    remove_tree(&vendor::entry_dir(&project, entry)).unwrap();
    let some = found(&world);
    assert_eq!(some.granted, [lunar.clone()].into());
    assert!(
        some.left_out[&plugins].starts_with("the kind of vendor lunar-plugins cannot be read"),
        "{some:?}"
    );
    // Lunar's URL cannot be reached.
    world
        .index
        .remotes
        .stand_in(LUNAR_URL, &world.base.join("gone.git"));
    let none = found(&world);
    assert!(none.granted.is_empty(), "{none:?}");
    assert!(
        none.left_out[&lunar].contains("could not be checked on the main branch"),
        "{none:?}"
    );
}

/// `trust init` withholds the flag from a URL when any row at it fails,
/// whatever the order of the rows: here a second vendor at lunar's URL
/// whose kind cannot be read, before and after the row that passes.
#[test]
fn trust_init_withholds_a_url_when_any_of_its_rows_fails() {
    let mut world = World::new("init-shared-url");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let project = Project::load(&world.root).unwrap();
    let locked = Lock::load(&world.root).unwrap();
    let lunar = locked.vendor("lunar").unwrap().clone();
    let url = "github.com/lunar-example/vendor";
    for first in [true, false] {
        let mut lock = locked.clone();
        let mut other = lunar.clone();
        other.id = "unlisted".to_string();
        if first {
            lock.vendors.insert(0, other);
        } else {
            lock.vendors.push(other);
        }
        let found =
            vendor::init_features_with(&project, &world.home, &lock, &world.index.remotes).unwrap();
        assert!(found.granted.is_empty(), "{first}: {found:?}");
        assert!(
            found.left_out[url].starts_with("the kind of vendor unlisted cannot be read"),
            "{first}: {found:?}"
        );
    }
}

/// A vendor directory that is an ordinary directory inside another
/// checkout is no clone, even when that checkout has the locked commit:
/// its kind cannot be read, and it counts as a repository with features.
#[test]
fn a_directory_inside_another_checkout_is_no_clone_of_a_known_kind() {
    let mut world = World::new("nested-kind");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let project = Project::load(&world.root).unwrap();
    let entry = project.config.vendor("lunar-plugins").unwrap().clone();
    // The clone stays where it was, with the locked commit; lunar.toml
    // now names an ordinary directory inside it.
    let nested = vendor::entry_dir(&project, &entry).join("nested");
    fs::create_dir(&nested).unwrap();
    let toml = world.text("lunar.toml").unwrap();
    let local = format!("local = \"{}\"", entry.local);
    assert_eq!(toml.matches(&local).count(), 1, "{toml}");
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(&local, &format!("local = \"{}/nested\"", entry.local)),
    )
    .unwrap();
    let project = Project::load(&world.root).unwrap();
    let lock = Lock::load(&world.root).unwrap();
    let found =
        vendor::init_features_with(&project, &world.home, &lock, &world.index.remotes).unwrap();
    let plugins = "github.com/lunar-example/lunar-plugins";
    assert!(
        found.left_out[plugins].starts_with("the kind of vendor lunar-plugins cannot be read"),
        "{found:?}"
    );
    // `trust add --features` checks its locked commit on main.
    let checked =
        vendor::features_checked_with(&project, &world.home, plugins, &world.index.remotes)
            .unwrap();
    assert_eq!(
        checked
            .commits
            .iter()
            .map(|c| c.vendor.as_str())
            .collect::<Vec<_>>(),
        ["lunar-plugins"]
    );
}

/// A lock that is written for another row keeps the lunar row, whose URL
/// has `features = true`: its commit is not checked again, so an
/// unreachable URL does not matter.
#[test]
fn a_kept_feature_row_with_the_flag_is_not_checked_again() {
    let mut world = World::new("kept-feature-row");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    let lunar = Lock::load(&world.root).unwrap().vendor("lunar").cloned();
    world
        .index
        .remotes
        .stand_in(LUNAR_URL, &world.base.join("gone.git"));
    let report = world.add(&["lunar-plugins"], None).unwrap();
    assert!(
        report.written.contains(&"lunar.lock".to_string()),
        "{report:?}"
    );
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").cloned(), lunar);
    assert!(lock.vendor("lunar-plugins").is_some());
}

/// A project with lunar locked without a tag at the main of its clone,
/// which then moves one commit ahead; lunar-plugins is listed in the
/// index. lunar's lock row.
fn untagged_lunar_ahead(world: &mut World) -> crate::config::lock::LockedVendor {
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    let toml = world.text("lunar.toml").unwrap();
    assert!(toml.contains("    tag = \"v1\",\n"), "{toml}");
    fs::write(
        world.root.join("lunar.toml"),
        toml.replacen("    tag = \"v1\",\n", "", 1),
    )
    .unwrap();
    let clone = world.base.join("vendor");
    git(&clone, &["checkout", "-q", "-b", "main"]);
    let project = Project::load(&world.root).unwrap();
    vendor::lock_with(&project, &world.home, None, &world.index.remotes).unwrap();
    let row = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .cloned()
        .unwrap();
    assert_eq!(row.tag, None);
    assert_eq!(row.commit, head(&clone));
    write(&clone, "core/a/new.c", "x\n");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "ahead"]);
    assert_ne!(row.commit, head(&clone));
    row
}

#[test]
fn a_change_written_by_hand_after_a_failure_leaves_untagged_vendors_alone() {
    let mut world = World::new("fault-untagged");
    let row = untagged_lunar_ahead(&mut world);
    let toml = world.text("lunar.toml").unwrap();
    let err = with_fault(Fault::BeforeToml, || world.add(&["lunar-plugins"], None)).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    let report = error_report(&err);
    assert_eq!(report.next.len(), 2, "{report:?}");
    assert!(report.next[0].contains(" checkout --detach "), "{report:?}");
    assert_eq!(report.next[1], "lunar vendor show");
    let text = format!("{err:#}");
    assert!(
        text.contains("`lunar vendor lock` would also move the vendors without a tag"),
        "{text}"
    );
    // As the hint says: the entry by hand, the checkout, `vendor show`.
    let start = text
        .find("add to the vendor list of lunar.toml:\n\n")
        .unwrap()
        + "add to the vendor list of lunar.toml:\n\n".len();
    let entry = &text[start..start + text[start..].find("  },\n").unwrap() + "  },\n".len()];
    let list_end = toml.find("\n]\n").unwrap() + 1;
    fs::write(
        world.root.join("lunar.toml"),
        format!("{}{entry}{}", &toml[..list_end], &toml[list_end..]),
    )
    .unwrap();
    run_shell(&report.next[0]);
    let locked = Lock::load(&world.root).unwrap();
    assert_eq!(locked.vendor("lunar").cloned(), Some(row.clone()));
    let shown = vendor::show(&Project::load(&world.root).unwrap(), &world.home).unwrap();
    let state = |id: &str| {
        shown
            .vendors
            .iter()
            .find(|v| v.id == id)
            .map(|v| v.state.clone())
            .unwrap()
    };
    assert_eq!(state("lunar-plugins"), "in sync");
    assert_eq!(state("lunar"), "local main differs from the lock");
    assert_eq!(Lock::load(&world.root).unwrap(), locked);
    // What the hint warns of: `vendor lock` moves lunar to its main, once
    // that commit is on the main branch of lunar's URL: before, it is
    // refused and nothing is written.
    let project = Project::load(&world.root).unwrap();
    let err = vendor::lock_with(&project, &world.home, None, &world.index.remotes).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!(
            "commit {} of vendor lunar is not on the main branch of github.com/lunar-example/vendor",
            head(&world.base.join("vendor"))
        )),
        "{err:#}"
    );
    assert_eq!(Lock::load(&world.root).unwrap(), locked);
    let remote = world.remote(LUNAR_URL);
    git(
        &world.base.join("vendor"),
        &[
            "push",
            "-q",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    vendor::lock_with(&project, &world.home, None, &world.index.remotes).unwrap();
    let moved = Lock::load(&world.root).unwrap();
    assert_eq!(
        moved.vendor("lunar").unwrap().commit,
        head(&world.base.join("vendor"))
    );
    assert_ne!(moved.vendor("lunar").unwrap().commit, row.commit);
}

#[test]
fn an_override_added_after_the_lock_needs_vendor_lock_first() {
    let mut world = World::new("override");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    // A project plugin of the same name overrides the vendor's.
    write(
        &world.root,
        "plugins/lunar-plugins-probe/plugin.toml",
        &plugin_toml("lunar-plugins-probe"),
    );
    write(
        &world.root,
        "plugins/lunar-plugins-probe/run.sh",
        "#!/bin/sh\n",
    );
    world.plugins("tools", TOOLS_URL, "lunar", false);
    world.trust(TOOLS_URL);
    let before = world.files();
    let err = world.add(&["tools"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("lunar.lock is out of date for lunar-plugins: run `lunar vendor lock` first"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    // After `lunar vendor lock` it is added.
    let project = Project::load(&world.root).unwrap();
    crate::build::vendor_index::with_cache(&world.base.join("no-cache"), || {
        vendor::lock_with(&project, &world.home, None, &world.index.remotes)
    })
    .unwrap();
    world.add(&["tools"], None).unwrap();
}

#[test]
fn requests_are_index_ids_with_tags() {
    let request = AddRequest::parse("acme/tools@v1.2").unwrap();
    assert_eq!(request.query, "acme/tools");
    assert_eq!(request.id(), "tools");
    assert_eq!(request.tag.as_deref(), Some("v1.2"));
    for bad in ["", "acme/", "tools@", "/tools"] {
        assert!(AddRequest::parse(bad).is_err(), "{bad}");
    }
}

/// A clone with tag v1 at its own commit, and a repository whose
/// fetched tag ref is another commit; the base directory.
fn import_case(name: &str) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let base =
        std::env::temp_dir().join(format!("lunar-vendor-import-{name}-{}", std::process::id()));
    let _ = remove_tree(&base);
    let clone = base.join("clone");
    write(&clone, "mine.txt", "mine\n");
    git(&clone, &["init", "-q", "-b", "main"]);
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "mine"]);
    let mine = head(&clone);
    let fetched = base.join("fetched");
    write(&fetched, "theirs.txt", "theirs\n");
    git(&fetched, &["init", "-q", "-b", "main"]);
    git(&fetched, &["add", "-A"]);
    git(&fetched, &["commit", "-q", "-m", "theirs"]);
    let theirs = head(&fetched);
    git(
        &fetched,
        &["update-ref", crate::index::fetch::FETCHED, &theirs],
    );
    (base, clone, fetched, mine, theirs)
}

#[test]
fn an_import_never_replaces_a_tag_and_is_checked_in_the_clone() {
    let (base, clone, fetched, mine, theirs) = import_case("tag");
    let tmp = base.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    // A tag of the clone at its own commit stays.
    git(&clone, &["tag", "v1"]);
    let why = import(&tmp, &clone, &fetched, "v1", &theirs).unwrap_err();
    assert!(why.contains("without replacing a tag"), "{why}");
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1"]), mine);
    // What the clone holds after the import must be the pinned commit.
    let why = import(&tmp, &clone, &fetched, "v2", &mine).unwrap_err();
    assert!(why.contains(&format!("is {theirs}")), "{why}");
    import(&tmp, &clone, &fetched, "v3", &theirs).unwrap();
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v3"]), theirs);
    let _ = remove_tree(&base);
}

/// Changes lunar.toml while the trust gate asks.
struct Meddler {
    path: PathBuf,
}

impl Confirmer for Meddler {
    fn ask(&self, _shown: &str, _question: &str) -> bool {
        let text = fs::read_to_string(&self.path).unwrap();
        fs::write(&self.path, format!("# changed meanwhile\n{text}")).unwrap();
        true
    }
}

#[test]
fn a_lunar_toml_changed_meanwhile_is_not_overwritten() {
    let mut world = World::new("meanwhile");
    world.lunar("");
    let meddler = Meddler {
        path: world.root.join("lunar.toml"),
    };
    let err = world.add(&["lunar"], Some(&meddler)).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    let text = format!("{err:#}");
    assert!(text.contains("changed while the command ran"), "{text}");
    assert!(
        text.contains("lunar.lock written; lunar.toml not written"),
        "{text}"
    );
    let toml = world.text("lunar.toml").unwrap();
    assert!(toml.starts_with("# changed meanwhile\n"), "{toml}");
    assert!(!toml.contains("\nvendor = ["), "{toml}");
}

#[test]
fn a_row_that_disagrees_with_lunar_toml_stops_before_the_fetch() {
    let mut world = World::new("stale-row");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    // The tag of lunar changes in lunar.toml after the lock.
    let toml = world.text("lunar.toml").unwrap();
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace("tag = \"v1\"", "tag = \"v2\""),
    )
    .unwrap();
    let before = world.files();
    let err = world.add(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}")
            .contains("lunar.lock is out of date for lunar: run `lunar vendor lock` first"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    assert!(!world.base.join("lunar-plugins").exists());
}

/// The environment variable that runs
/// [`the_callers_git_dir_never_reaches_a_new_clone`] as the child.
const GIT_DIR_CHILD: &str = "LUNAR_TEST_VENDOR_ADD_GIT_DIR_CHILD";

#[test]
fn the_callers_git_dir_never_reaches_a_new_clone() {
    if std::env::var_os(GIT_DIR_CHILD).is_some() {
        // The child, run with GIT_DIR naming another repository, as from a
        // git hook: the project's parent directory is a working tree too.
        let mut world = World::new("git-dir");
        let (_, commit) = world.lunar("");
        world.trust(LUNAR_URL);
        git(&world.base, &["init", "-q", "-b", "main"]);
        let result = world.add(&["lunar"], None);
        assert_eq!(git(&world.base, &["remote"]), "", "{result:?}");
        assert_eq!(git(&world.base, &["tag", "-l"]), "", "{result:?}");
        let clone = world.base.join("vendor");
        assert!(clone.join(".git").is_dir(), "{result:?}");
        assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1^{commit}"]), commit);
        result.unwrap();
        return;
    }
    let outer = std::env::temp_dir().join(format!(
        "lunar-vendor-add-git-dir-outer-{}",
        std::process::id()
    ));
    let _ = remove_tree(&outer);
    write(&outer, "README", "outer\n");
    git(&outer, &["init", "-q", "-b", "main"]);
    git(&outer, &["add", "-A"]);
    git(&outer, &["commit", "-q", "-m", "outer"]);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "build::vendor_change::tests::the_callers_git_dir_never_reaches_a_new_clone",
            "--nocapture",
        ])
        .env(GIT_DIR_CHILD, "1")
        .env("GIT_DIR", outer.join(".git"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    assert_eq!(git(&outer, &["remote"]), "");
    assert_eq!(git(&outer, &["tag", "-l"]), "");
    let _ = remove_tree(&outer);
}

#[test]
fn a_directory_that_appears_after_the_checks_is_checked_again() {
    let mut world = World::new("raced");
    world.lunar("");
    world.trust(LUNAR_URL);
    // The project's parent directory is a working tree.
    git(&world.base, &["init", "-q", "-b", "main"]);
    let before = world.files();
    let err = with_fault(Fault::Raced, || world.add(&["lunar"], None)).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
    let text = format!("{err:#}");
    assert!(text.contains("is not a git repository"), "{text}");
    assert!(!text.contains("stay in"), "{text}");
    assert_eq!(world.files(), before);
    assert_eq!(git(&world.base, &["tag", "-l"]), "");
    assert_eq!(git(&world.base, &["remote"]), "");
    assert!(!world.base.join("vendor/.git").exists());
}

#[test]
fn a_clone_directory_that_climbs_back_after_a_name_is_refused() {
    let mut world = World::new("climb");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    let before = world.files();
    // `../missing/../vendor` is lunar's clone once `missing` exists.
    let err = world
        .add_options(
            &AddOptions {
                requests: vec![AddRequest::parse("lunar-plugins").unwrap()],
                local: Some("../missing/../vendor".to_string()),
                ..AddOptions::default()
            },
            None,
        )
        .unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    let report = error_report(&err);
    assert!(
        report
            .hint
            .as_deref()
            .is_some_and(|h| h.starts_with("write a plain path")),
        "{:?}",
        report.hint
    );
    assert!(!world.base.join("missing").exists());
    assert_eq!(world.files(), before);
    // A leading `../` is plain.
    let report = world
        .add_options(
            &AddOptions {
                requests: vec![AddRequest::parse("lunar-plugins").unwrap()],
                local: Some("../../plugins-clone".to_string()),
                ..AddOptions::default()
            },
            None,
        )
        .unwrap();
    assert!(report.vendors[0].created);
    assert!(
        world
            .base
            .parent()
            .unwrap()
            .join("plugins-clone/.git")
            .is_dir()
    );
    let _ = remove_tree(&world.base.parent().unwrap().join("plugins-clone"));
}

#[test]
fn a_created_directory_replaced_before_its_checkout_is_left_alone() {
    let mut world = World::new("replaced");
    let (_, commit) = world.lunar("");
    world.trust(LUNAR_URL);
    let clone = world.base.join("vendor");
    let report = with_fault(Fault::Replaced, || world.add(&["lunar"], None)).unwrap();
    // The directory there now is not the one this run created: nothing
    // is checked out in it, and the command comes with a note.
    assert!(!report.vendors[0].created);
    assert!(!clone.join(".git").exists());
    let moved = clone.with_extension("replaced");
    assert!(moved.join(".git").is_dir());
    assert!(!moved.join("vendor.toml").exists());
    assert_eq!(report.next.len(), 1, "{:?}", report.next);
    assert!(
        report.next[0].ends_with(&format!(" checkout --detach {commit}")),
        "{:?}",
        report.next
    );
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("was replaced meanwhile, so it was not checked out")),
        "{:?}",
        report.notes
    );
    drop(world);

    // lunar.toml not written: the replaced directory is not offered as a
    // new clone to check out.
    let mut world = World::new("replaced-toml");
    world.lunar("");
    world.trust(LUNAR_URL);
    let err = with_faults(&[Fault::BeforeToml, Fault::Replaced], || {
        world.add(&["lunar"], None)
    })
    .unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    assert_eq!(error_report(&err).next, ["lunar vendor show"]);
    let text = format!("{err:#}");
    assert!(text.contains("was replaced meanwhile"), "{text}");
}

#[test]
fn a_linked_project_directory_puts_the_clone_where_the_lock_reads_it() {
    let mut world = World::new("linked");
    let (_, commit) = world.lunar("");
    world.trust(LUNAR_URL);
    // The project is reached through a link in another directory, whose
    // `..` is not the project's parent.
    let elsewhere = world.base.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let link = elsewhere.join("link");
    std::os::unix::fs::symlink(&world.root, &link).unwrap();
    let sources = Sources {
        cache: Cache::at(world.index.dir.join("cache/lunar/index")),
        remotes: &world.index.remotes,
    };
    let options = AddOptions {
        requests: vec![AddRequest::parse("lunar").unwrap()],
        ..AddOptions::default()
    };
    let project = Project::load_without_lunar_vendor(&link).unwrap();
    add_with(&project, &world.home, &options, None, &sources).unwrap();
    assert!(!elsewhere.join("vendor").exists());
    assert_eq!(head(&world.base.join("vendor")), commit);
    let before = world.text("lunar.lock");
    let project = Project::load(&link).unwrap();
    crate::build::vendor_index::with_cache(&world.base.join("no-cache"), || {
        vendor::lock_with(&project, &world.home, None, &world.index.remotes)
    })
    .unwrap();
    assert_eq!(world.text("lunar.lock"), before);
}

#[test]
fn a_clone_directory_is_a_plain_name_of_the_url() {
    for (url, name) in [
        ("https://github.com/o/linux.git", Some("linux")),
        ("https://github.com/o/lunar_x-1.2/", Some("lunar_x-1.2")),
        ("git@github.com:o/tools.git", Some("tools")),
        ("https://github.com/o/x:..", None),
        ("https://github.com/o/x:.git", None),
        ("https://github.com/o/x:linux", None),
        ("https://github.com/o/..", None),
        ("https://github.com/o/a%2f", None),
    ] {
        assert_eq!(super::clone_name(url).as_deref(), name, "{url}");
    }
    let mut world = World::new("odd-name");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let odd = "https://github.com/lunar-example/x:..";
    world.plugins("odd", odd, "lunar", false);
    world.trust(odd);
    let before = world.files();
    let err = world.add(&["odd"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(format!("{err:#}").contains("no directory name"), "{err:#}");
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor add odd --local <dir>"]
    );
    assert_eq!(world.files(), before);
}

#[test]
fn a_clone_of_another_repository_is_refused_without_its_credential() {
    let mut world = World::new("origin");
    let (_, commit) = world.lunar("");
    world.trust(LUNAR_URL);
    let clone = world.base.join("vendor");
    write(&clone, "mine.txt", "mine\n");
    git(&clone, &["init", "-q", "-b", "main"]);
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "mine"]);
    let before = world.files();
    // A path that differs in case is another repository on most hosts.
    git(
        &clone,
        &[
            "remote",
            "add",
            "origin",
            "https://GitHub.com/LUNAR-EXAMPLE/VENDOR",
        ],
    );
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
    assert!(git(&clone, &["tag", "-l"]).is_empty());
    // An origin with a credential is never printed.
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "origin",
            "https://x-access-token:PUBLIC-MARKER-SECRET@github.com/lunar-example/other",
        ],
    );
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
    let report = error_report(&err);
    let shown = format!("{err:#} {:?} {:?}", report.hint, report.next);
    assert!(!shown.contains("PUBLIC-MARKER-SECRET"), "{shown}");
    assert!(shown.contains("github.com/lunar-example/other"), "{shown}");
    assert_eq!(world.files(), before);
    // Nor in the scp-like form, whose user is the credential.
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "origin",
            "ghp_SCP-MARKER-SECRET@github.com:lunar-example/other.git",
        ],
    );
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
    let report = error_report(&err);
    let shown = format!("{err:#} {:?} {:?}", report.hint, report.next);
    assert!(!shown.contains("SCP-MARKER-SECRET"), "{shown}");
    assert!(shown.contains("@github.com:lunar-example/other"), "{shown}");
    // Two origin URLs are ambiguous, whichever of them is the vendor's:
    // git fetches from the first.
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/lunar-example/other",
        ],
    );
    git(
        &clone,
        &[
            "config",
            "--add",
            "remote.origin.url",
            "https://github.com/lunar-example/vendor",
        ],
    );
    let err = world.add(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.directory_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("its origin is ambiguous: remote.origin.url has 2 values"),
        "{err:#}"
    );
    assert!(git(&clone, &["tag", "-l"]).is_empty());
    assert_eq!(world.files(), before);
    git(
        &clone,
        &[
            "config",
            "--replace-all",
            "remote.origin.url",
            "https://github.com/lunar-example/other",
        ],
    );
    // The vendor's own URL with a credential, and another case of its
    // host, is the vendor's clone.
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "origin",
            "https://x-access-token:PUBLIC-MARKER-SECRET@GitHub.com/lunar-example/vendor.git",
        ],
    );
    world.add(&["lunar"], None).unwrap();
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1^{commit}"]), commit);
}

#[test]
fn an_import_runs_no_hook_and_refuses_a_rewritten_path() {
    let (base, clone, fetched, _, theirs) = import_case("isolated");
    let tmp = base.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    // A hook of the clone would run at the ref update.
    let marker = base.join("hook-ran");
    let hook = clone.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&hook, permissions).unwrap();
    import(&tmp, &clone, &fetched, "v1", &theirs).unwrap();
    assert!(!marker.exists());
    // The clone's configuration sends the path elsewhere.
    let other = base.join("other");
    git(
        &clone,
        &[
            "config",
            &format!("url.{}.insteadOf", other.display()),
            &fetched.display().to_string(),
        ],
    );
    let why = import(&tmp, &clone, &fetched, "v2", &theirs).unwrap_err();
    assert!(why.contains("rewrites the path"), "{why}");
    assert!(git(&clone, &["tag", "-l", "v2"]).is_empty());
    let _ = remove_tree(&base);
}

#[test]
fn an_annotated_release_tag_is_added_at_its_commit() {
    let mut world = World::new("annotated");
    let (work, commit) = world.lunar("");
    git(&work, &["tag", "-f", "-a", "v1", "-m", "release", &commit]);
    git(&work, &["push", "-q", "-f", "origin", "refs/tags/v1"]);
    world.trust(LUNAR_URL);
    let report = world.add(&["lunar"], None).unwrap();
    assert_eq!(report.vendors[0].commit, commit);
    assert_eq!(head(&world.base.join("vendor")), commit);
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar")
            .unwrap()
            .commit,
        commit
    );
}

#[test]
fn lunar_toml_is_staged_in_a_file_of_its_own() {
    let mut world = World::new("staging");
    world.lunar("");
    world.trust(LUNAR_URL);
    // Another writer's staging file of the old fixed name stays as it is.
    let other = world.root.join("lunar.toml.new");
    fs::write(&other, "another writer\n").unwrap();
    world.add(&["lunar"], None).unwrap();
    assert_eq!(fs::read_to_string(&other).unwrap(), "another writer\n");
    let left: Vec<String> = fs::read_dir(&world.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("lunar.toml.new."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(world.text("lunar.toml").unwrap().contains("id = \"lunar\""));
}

#[path = "vendor_update_tests.rs"]
mod update;

/// A project from before the flag: `vendor add` reads lunar's vendors at
/// its locked commit only once trust.toml has its URL with
/// `features = true`, so it is refused with the command that adds the
/// flag, even with a terminal, before anything is fetched or asked.
#[test]
fn an_add_without_the_flag_for_lunar_is_refused_before_lunar_is_read() {
    let mut world = World::new("partial-features");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    without_features(&world);
    let before = world.files();
    let yes = Answer::new(true);
    for confirmer in [None, Some(&yes as &dyn Confirmer)] {
        let err = world.add(&["lunar-plugins"], confirmer).unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains(
                "vendor lunar: github.com/lunar-example/vendor puts code into the kernel build, but trust.toml has no features = true for it"
            ),
            "{err:#}"
        );
        assert_eq!(
            report.next,
            ["lunar trust add 'github.com/lunar-example/vendor' --features"]
        );
        assert_eq!(world.files(), before);
    }
    assert!(yes.shown.lock().unwrap().is_empty());
    assert!(!world.base.join("lunar-plugins").exists());
    // As `next` says: then the vendor is added, lunar's row kept.
    let lunar = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar")
        .unwrap()
        .clone();
    world.run_trust_commands(&error_report(&world.add(&["lunar-plugins"], None).unwrap_err()).next);
    world.add(&["lunar-plugins"], None).unwrap();
    assert_eq!(
        Lock::load(&world.root).unwrap().vendor("lunar"),
        Some(&lunar)
    );
}
