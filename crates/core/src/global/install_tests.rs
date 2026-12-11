// SPDX-License-Identifier: Apache-2.0
//! The `--global` vendor commands end to end: an official index and vendor
//! repositories, all local repositories that stand in for their URLs
//! ([`Remotes`]); the data directory and the index cache are passed in, so
//! that no test reads or writes those of the user who runs them.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Mutex;

use super::*;
use crate::config::trust::Confirmer;
use crate::index::OFFICIAL_INDEX;
use crate::index::catalog_tests::Fixture;
use crate::index::format::{Derived, DerivedRelease, Kind};
use crate::index::tests::{git, write};
use crate::infra::error::error_report;
use crate::infra::home::remove_tree;

const ACME: &str = "https://github.com/acme/lunar-tools";
const OTHER: &str = "https://github.com/other/lunar-tools";

/// A confirmer that answers `yes`, keeps what it was shown, and runs
/// `meanwhile` before it answers (another command at the same time).
struct Answer {
    yes: bool,
    shown: Mutex<String>,
    meanwhile: Box<dyn Fn() + Send + Sync>,
}

impl Answer {
    fn new(yes: bool) -> Self {
        Self::with(yes, || {})
    }

    fn with(yes: bool, meanwhile: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            yes,
            shown: Mutex::new(String::new()),
            meanwhile: Box::new(meanwhile),
        }
    }

    fn shown(&self) -> String {
        self.shown.lock().unwrap().clone()
    }
}

impl Confirmer for Answer {
    fn ask(&self, shown: &str, _question: &str) -> bool {
        self.shown.lock().unwrap().push_str(shown);
        (self.meanwhile)();
        self.yes
    }
}

/// A command plugin `name` with `commands` and `reads`, plus `extra`
/// lines of plugin.toml.
fn plugin(name: &str, commands: &[&str], reads: &[&str], extra: &str) -> String {
    let quoted = |items: &[&str]| {
        items
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "schema = 1\nname = \"{name}\"\nversion = \"1\"\ncommands = [{}]\nreads = [{}]\n{extra}\n[entry]\nexec = [\"run.sh\"]\n",
        quoted(commands),
        quoted(reads)
    )
}

/// The root vendor.toml of the vendor without features `id`, with
/// `requires` lines, listing `plugins` below `p/`.
fn vendor_toml(id: &str, requires: &str, plugins: &[&str]) -> String {
    let listed: Vec<String> = plugins.iter().map(|p| format!("\"p/{p}\"")).collect();
    format!(
        "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nvisibility = \"public\"\n{requires}plugins = [{}]\n\n[license]\nspdx = \"Apache-2.0\"\n",
        listed.join(", ")
    )
}

/// The files of a vendor `id` with the plugins `(name, plugin.toml)`.
fn files(id: &str, requires: &str, plugins: &[(&str, String)]) -> Vec<(String, String)> {
    let names: Vec<&str> = plugins.iter().map(|(n, _)| *n).collect();
    let mut files = vec![("vendor.toml".to_string(), vendor_toml(id, requires, &names))];
    for (name, text) in plugins {
        files.push((format!("p/{name}/plugin.toml"), text.clone()));
        files.push((format!("p/{name}/run.sh"), "#!/bin/sh\n".to_string()));
    }
    files
}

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

fn code(err: &anyhow::Error) -> &'static str {
    error_report(err).code
}

/// An official index, the vendor repositories it lists, a data directory
/// and an index cache of the test's own.
struct World {
    base: PathBuf,
    index: Fixture,
    official: PathBuf,
    /// The releases published per vendor ID, oldest first.
    releases: std::collections::BTreeMap<String, (String, Vec<DerivedRelease>)>,
    project: Option<PathBuf>,
    data: PathBuf,
}

impl World {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "lunar-global-install-{name}-{}",
            std::process::id()
        ));
        let _ = remove_tree(&base);
        fs::create_dir_all(base.join("home/tmp")).unwrap();
        let mut index = Fixture::new(&format!("global-{name}"));
        let official = index.index(OFFICIAL_INDEX, "official").work;
        Self {
            data: base.join("data/lunar"),
            base,
            index,
            official,
            releases: Default::default(),
            project: None,
        }
    }

    fn env(&self) -> Env<'_> {
        Env {
            data: self.data.clone(),
            cache: Cache::at(self.index.dir.join("cache/lunar/index")),
            remotes: &self.index.remotes,
            project: self.project.clone(),
            tmp: self.base.join("home/tmp"),
            meanwhile: None,
        }
    }

    fn work(&self, url: &str) -> PathBuf {
        let name = url.trim_start_matches("https://").replace(['/', '.'], "-");
        self.base.join("work").join(name)
    }

    /// A repository on main that stands in for `url`, with `files`.
    fn repo(&mut self, url: &str, files: &[(String, String)]) {
        let name = url.trim_start_matches("https://").replace(['/', '.'], "-");
        let bare = self.base.join("remotes").join(format!("{name}.git"));
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let work = self.work(url);
        for (path, text) in files {
            write(&work, path, text);
        }
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        self.commit(url, "first");
        self.index.remotes.stand_in(url, &bare);
    }

    /// Commits what the clone of `url` has and pushes main.
    fn commit(&self, url: &str, message: &str) -> String {
        let work = self.work(url);
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    /// Changes `files` of the clone of `url` and commits them.
    fn change(&self, url: &str, files: &[(String, String)]) -> String {
        let work = self.work(url);
        for (path, text) in files {
            write(&work, path, text);
        }
        self.commit(url, "change")
    }

    /// Tags the head of the clone of `url` and pushes the tag; its commit.
    fn tag(&self, url: &str, tag: &str) -> String {
        let work = self.work(url);
        git(&work, &["tag", tag]);
        git(
            &work,
            &["push", "-q", "origin", &format!("refs/tags/{tag}")],
        );
        git(&work, &["rev-parse", "HEAD"])
    }

    /// Lists `release` of `id` at `url` in the official index, after the
    /// ones published before.
    fn publish(&mut self, id: &str, url: &str, release: DerivedRelease) {
        let entry = self
            .releases
            .entry(id.to_string())
            .or_insert_with(|| (url.to_string(), Vec::new()));
        entry.0 = url.to_string();
        entry.1.push(release);
        self.list(id);
    }

    /// Drops release `tag` of `id` from the official index.
    fn unpublish(&mut self, id: &str, tag: &str) {
        let entry = self.releases.get_mut(id).unwrap();
        entry.1.retain(|r| r.tag != tag);
        self.list(id);
    }

    /// Writes the entry of `id` in the official index and pushes it.
    fn list(&self, id: &str) {
        let (url, rows) = self.releases[id].clone();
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

    /// A vendor `id` at `url` with `plugins`, released as `v1` and listed.
    fn vendor(&mut self, id: &str, url: &str, plugins: &[(&str, String)]) -> String {
        self.repo(url, &files(id, "", plugins));
        let commit = self.tag(url, "v1");
        self.publish(id, url, row("v1", &commit, Kind::Plugins));
        commit
    }

    /// Changes the plugins of `id` at `url`, released as `tag` and listed.
    fn release(&mut self, id: &str, url: &str, tag: &str, plugins: &[(&str, String)]) -> String {
        self.change(url, &files(id, "", plugins));
        let commit = self.tag(url, tag);
        self.publish(id, url, row(tag, &commit, Kind::Plugins));
        commit
    }

    fn add(&self, ids: &[&str], confirmer: Option<&dyn Confirmer>) -> Result<Report> {
        let options = AddOptions {
            requests: ids.iter().map(|a| AddRequest::parse(a).unwrap()).collect(),
            allow_yanked: false,
        };
        add_with(&self.env(), &options, confirmer)
    }

    fn update(&self, ids: &[&str], confirmer: Option<&dyn Confirmer>) -> Result<Report> {
        let options = UpdateOptions {
            ids: ids.iter().map(ToString::to_string).collect(),
            ..UpdateOptions::default()
        };
        update_with(&self.env(), &options, confirmer)
    }

    fn global_toml(&self) -> Option<String> {
        fs::read_to_string(self.data.join(FILE)).ok()
    }

    fn document(&self) -> Document {
        Document::parse(&self.global_toml().unwrap()).unwrap()
    }

    fn repository(&self, url: &str) -> PathBuf {
        self.data
            .join(super::super::VENDORS_DIR)
            .join(super::super::repository_name(url).unwrap())
    }

    /// Deletes `refs/tags/<tag>` in the bare repository of `url`.
    fn untag(&self, url: &str, tag: &str) {
        git(&self.repository(url), &["tag", "-d", tag]);
    }

    /// Points `refs/tags/<tag>` of the bare repository of `url` at a
    /// commit of another history; that commit.
    fn tag_elsewhere(&self, url: &str, tag: &str) -> String {
        let repo = self.repository(url);
        let elsewhere = self.base.join("elsewhere");
        write(&elsewhere, "a", "a");
        git(&elsewhere, &["init", "-q", "-b", "main"]);
        git(&elsewhere, &["add", "-A"]);
        git(&elsewhere, &["commit", "-q", "-m", "a"]);
        git(
            &elsewhere,
            &[
                "push",
                "-q",
                "-f",
                repo.to_str().unwrap(),
                &format!("HEAD:refs/tags/{tag}"),
            ],
        );
        git(&elsewhere, &["rev-parse", "HEAD"])
    }

    /// The commit of `refs/tags/<tag>` in the bare repository of `url`.
    fn bare_tag(&self, url: &str, tag: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(self.repository(url))
            .args([
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/tags/{tag}^{{commit}}"),
            ])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = remove_tree(&self.base);
        let _ = remove_tree(&self.index.dir);
    }
}

fn kfmt() -> (&'static str, String) {
    ("kfmt", plugin("kfmt", &["kfmt"], &["vendor"], ""))
}

#[test]
fn add_outside_a_project_installs_once_the_terminal_says_yes() {
    let mut world = World::new("add");
    let commit = world.vendor("acme", ACME, &[kfmt()]);
    let yes = Answer::new(true);
    let report = world.add(&["acme"], Some(&yes)).unwrap();
    let shown = yes.shown();
    assert!(shown.contains("global vendor acme v1"), "{shown}");
    assert!(shown.contains(&commit), "{shown}");
    assert!(
        shown.contains("plugin kfmt: commands kfmt; reads vendor"),
        "{shown}"
    );
    assert_eq!(report.vendors[0].plugins.len(), 1);
    assert!(report.vendors[0].changed);
    let document = world.document();
    assert_eq!(
        document.vendor,
        vec![GlobalVendor {
            id: "acme".to_string(),
            url: ACME.to_string(),
            tag: "v1".to_string(),
            commit: commit.clone(),
        }]
    );
    assert_eq!(document.plugin[0].name, "kfmt");
    assert_eq!(document.plugin[0].from, "global:acme");
    assert_eq!(document.plugin[0].path, "p/kfmt");
    assert_eq!(document.plugin[0].commit, commit);
    assert_eq!(document.plugin[0].reads, vec!["vendor".to_string()]);
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(commit.as_str()));
    let mode = fs::metadata(world.repository(ACME))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);

    // Shown, and a newer release noted from the cache.
    let shown = show_with(&world.env()).unwrap();
    assert_eq!(shown.vendors[0].plugins, vec!["kfmt".to_string()]);
    assert_eq!(shown.vendors[0].newer, None);
    world.release("acme", ACME, "v2", &[kfmt()]);
    let refreshed = world.env().official(&mut Vec::new()).unwrap();
    assert!(refreshed.is_read());
    let shown = show_with(&world.env()).unwrap();
    assert_eq!(shown.vendors[0].newer.as_deref(), Some("v2"));
}

#[test]
fn add_without_a_terminal_writes_nothing() {
    let mut world = World::new("unconfirmed");
    world.vendor("acme", ACME, &[kfmt()]);
    let err = world.add(&["acme"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(world.global_toml().is_none());
    assert!(!world.repository(ACME).exists());
    assert_eq!(world.bare_tag(ACME, "v1"), None);
}

#[test]
fn add_declined_writes_nothing() {
    let mut world = World::new("declined");
    world.vendor("acme", ACME, &[kfmt()]);
    let no = Answer::new(false);
    let err = world.add(&["lunar/acme"], Some(&no)).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert!(no.shown().contains("plugin kfmt"));
    assert!(world.global_toml().is_none());
    assert!(!world.repository(ACME).exists());
}

#[test]
fn another_index_is_refused() {
    let mut world = World::new("other-index");
    world.vendor("acme", ACME, &[kfmt()]);
    let err = world.add(&["acme-index/acme"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(format!("{err:#}").contains("official index"), "{err:#}");
}

#[test]
fn an_update_that_adds_a_command_or_a_source_asks_again() {
    let mut world = World::new("update-asks");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();

    world.release(
        "acme",
        ACME,
        "v2",
        &[("kfmt", plugin("kfmt", &["kfmt", "kcheck"], &["vendor"], ""))],
    );
    let err = world.update(&[], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(world.global_toml().unwrap(), before);
    let no = Answer::new(false);
    let err = world.update(&["acme"], Some(&no)).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert!(
        no.shown()
            .contains("~ plugin kfmt: commands kfmt -> kfmt, kcheck"),
        "{}",
        no.shown()
    );
    assert_eq!(world.global_toml().unwrap(), before);

    let v3 = world.release(
        "acme",
        ACME,
        "v3",
        &[(
            "kfmt",
            plugin("kfmt", &["kfmt", "kcheck"], &["vendor", "lunar"], ""),
        )],
    );
    let err = world.update(&[], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    let yes = Answer::new(true);
    let report = world.update(&[], Some(&yes)).unwrap();
    assert!(
        yes.shown().contains("reads vendor -> vendor, lunar"),
        "{}",
        yes.shown()
    );
    assert!(report.vendors[0].changed);
    let document = world.document();
    assert_eq!(document.vendor[0].tag, "v3");
    assert_eq!(document.plugin[0].commit, v3);
    assert_eq!(document.plugin[0].reads, vec!["vendor", "lunar"]);
    assert_eq!(world.bare_tag(ACME, "v3").as_deref(), Some(v3.as_str()));
}

#[test]
fn an_update_that_moves_only_the_commit_or_the_tag_writes_without_asking() {
    let mut world = World::new("update-commit");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();

    // Another script, the same rows but for the commit.
    world.change(
        ACME,
        &[("p/kfmt/run.sh".to_string(), "#!/bin/sh\necho\n".to_string())],
    );
    let v2 = world.tag(ACME, "v2");
    world.publish("acme", ACME, row("v2", &v2, Kind::Plugins));
    let report = world.update(&[], None).unwrap();
    assert!(report.vendors[0].changed);
    assert_eq!(report.written.len(), 1);
    let document = world.document();
    assert_eq!(document.vendor[0].tag, "v2");
    assert_eq!(document.vendor[0].commit, v2);
    assert_eq!(document.plugin[0].commit, v2);

    // Another tag of the same commit.
    let tagged = world.tag(ACME, "v2.1");
    assert_eq!(tagged, v2);
    world.publish("acme", ACME, row("v2.1", &v2, Kind::Plugins));
    world.update(&["acme"], None).unwrap();
    let document = world.document();
    assert_eq!(document.vendor[0].tag, "v2.1");
    assert_eq!(document.vendor[0].commit, v2);
    assert_eq!(world.bare_tag(ACME, "v2.1").as_deref(), Some(v2.as_str()));

    // Nothing left to move.
    let before = world.global_toml().unwrap();
    let report = world.update(&[], None).unwrap();
    assert!(report.written.is_empty());
    assert!(!report.vendors[0].changed);
    assert!(report.notes.iter().any(|n| n.contains("up to date")));
    assert_eq!(world.global_toml().unwrap(), before);
}

#[test]
fn an_untagged_update_never_moves_to_an_earlier_release() {
    let mut world = World::new("unlisted");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    world.release("acme", ACME, "v2", &[kfmt()]);
    world.update(&[], None).unwrap();
    assert_eq!(world.document().vendor[0].tag, "v2");
    let before = world.global_toml().unwrap();

    // The index drops v2: the installed release has no place among v1
    // and the others, and only --tag may move it.
    world.unpublish("acme", "v2");
    for ids in [&[][..], &["acme"][..]] {
        let err = world.update(ids, Some(&Answer::new(true))).unwrap_err();
        assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
        let report = error_report(&err);
        let hint = report.hint.unwrap_or_default();
        assert!(hint.contains("no longer listed"), "{hint}");
        assert_eq!(
            report.next,
            vec!["lunar vendor update --global acme --tag <tag>".to_string()]
        );
        assert_eq!(world.global_toml().unwrap(), before);
    }
    let options = UpdateOptions {
        ids: vec!["acme".to_string()],
        tag: Some("v1".to_string()),
        allow_yanked: false,
    };
    update_with(&world.env(), &options, None).unwrap();
    assert_eq!(world.document().vendor[0].tag, "v1");
}

#[test]
fn a_repository_with_features_is_refused() {
    let mut world = World::new("features");
    world.repo(ACME, &files("acme", "", &[kfmt()]));
    let commit = world.tag(ACME, "v1");
    let mut release = row("v1", &commit, Kind::Features);
    release.namespace = Some("acme".to_string());
    world.publish("acme", ACME, release);
    let err = world.add(&["acme"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("install it into a project: lunar vendor add acme"),
        "{err:#}"
    );
}

#[test]
fn a_vendor_level_hard_requires_is_refused() {
    // In the index row.
    let mut world = World::new("requires-row");
    world.repo(ACME, &files("acme", "requires = [\"lunar\"]\n", &[kfmt()]));
    let commit = world.tag(ACME, "v1");
    let mut release = row("v1", &commit, Kind::Plugins);
    release.requires = vec![VendorDep::Hard("lunar".to_string())];
    world.publish("acme", ACME, release);
    let err = world.add(&["acme"], None).unwrap_err();
    assert!(
        format!("{err:#}").contains("install it into a project"),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("vendor.toml"), "{err:#}");

    // Only in the vendor.toml of the fetched commit.
    let mut world = World::new("requires-file");
    world.repo(
        ACME,
        &files(
            "acme",
            "requires = [{ id = \"helper\", features = false }]\n",
            &[kfmt()],
        ),
    );
    let commit = world.tag(ACME, "v1");
    world.publish("acme", ACME, row("v1", &commit, Kind::Plugins));
    let yes = Answer::new(true);
    let err = world.add(&["acme"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("requires helper in its vendor.toml"),
        "{err:#}"
    );
    assert!(yes.shown().is_empty());
    assert!(world.global_toml().is_none());
}

#[test]
fn a_name_or_a_command_of_another_global_vendor_is_refused_before_asking() {
    let mut world = World::new("conflict");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();

    world.vendor(
        "other",
        OTHER,
        &[("kfmt", plugin("kfmt", &["kother"], &[], ""))],
    );
    let yes = Answer::new(true);
    let err = world.add(&["other"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("has the name of plugin kfmt"),
        "{err:#}"
    );
    assert!(yes.shown().is_empty(), "asked: {}", yes.shown());
    assert_eq!(world.global_toml().unwrap(), before);

    world.release(
        "other",
        OTHER,
        "v2",
        &[("kother", plugin("kother", &["kfmt"], &[], ""))],
    );
    let err = world.add(&["other"], Some(&yes)).unwrap_err();
    assert!(
        format!("{err:#}").contains("command kfmt of plugin kother"),
        "{err:#}"
    );
    assert!(yes.shown().is_empty(), "asked: {}", yes.shown());
    assert_eq!(world.global_toml().unwrap(), before);
}

#[test]
fn a_vendor_installed_while_the_terminal_asks_is_checked_again() {
    let mut world = World::new("conflict-meanwhile");
    world.vendor("acme", ACME, &[kfmt()]);
    world.vendor(
        "other",
        OTHER,
        &[("kfmt", plugin("kfmt", &["kother"], &[], ""))],
    );
    let data = world.data.clone();
    let installed = world.global_toml();
    assert!(installed.is_none());
    // While `add other` asks, acme is installed by another command: the
    // write is refused under the lock.
    let mut acme = Document::new();
    acme.vendor.push(GlobalVendor {
        id: "acme".to_string(),
        url: ACME.to_string(),
        tag: "v1".to_string(),
        commit: "1111111111111111111111111111111111111111".to_string(),
    });
    acme.plugin.push(GlobalPlugin {
        name: "kfmt".to_string(),
        from: "global:acme".to_string(),
        path: "p/kfmt".to_string(),
        commit: "1111111111111111111111111111111111111111".to_string(),
        permission: crate::plugin::Permission::Sandbox,
        commands: vec!["kfmt".to_string()],
        reads: Vec::new(),
    });
    let yes = Answer::with(true, move || {
        let store = Store::exclusive_in(data.clone(), None).unwrap();
        store.save(&acme).unwrap();
    });
    let err = world.add(&["other"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert_eq!(world.document().vendor.len(), 1);
    assert_eq!(world.document().vendor[0].id, "acme");
}

#[test]
fn a_vendor_installed_already_is_refused_by_id_and_by_url() {
    let mut world = World::new("installed");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let err = world.add(&["acme"], Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("already installed: lunar vendor update --global acme"),
        "{err:#}"
    );

    // The same repository under another ID.
    let mut document = world.document();
    document.vendor[0].id = "old-acme".to_string();
    document.vendor[0].url = format!("{ACME}.git");
    document.plugin[0].from = "global:old-acme".to_string();
    let store = Store::exclusive_in(world.data.clone(), None).unwrap();
    store.save(&document).unwrap();
    drop(store);
    let err = world.add(&["acme"], Some(&Answer::new(true))).unwrap_err();
    assert!(
        format!("{err:#}").contains("already installed: lunar vendor update --global old-acme"),
        "{err:#}"
    );
}

#[test]
fn an_update_from_another_url_is_refused() {
    let mut world = World::new("moved");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();
    world.repo(OTHER, &files("acme", "", &[kfmt()]));
    let commit = world.tag(OTHER, "v2");
    world.publish("acme", OTHER, row("v2", &commit, Kind::Plugins));
    let err = world.update(&[], Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    let hint = error_report(&err).hint.unwrap_or_default();
    assert!(hint.contains("remove it and add it again"), "{hint}");
    assert_eq!(world.global_toml().unwrap(), before);
}

#[test]
fn remove_asks_and_keeps_the_bare_repository() {
    let mut world = World::new("remove");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();
    let err = remove_with(&world.env(), "acme", None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(world.global_toml().unwrap(), before);
    let err = remove_with(&world.env(), "acme", Some(&Answer::new(false))).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert_eq!(world.global_toml().unwrap(), before);

    let report = remove_with(&world.env(), "acme", Some(&Answer::new(true))).unwrap();
    assert_eq!(report.removed, "acme");
    assert_eq!(PathBuf::from(&report.repository), world.repository(ACME));
    assert!(world.repository(ACME).exists());
    assert_eq!(world.document(), Document::new());
    let err = remove_with(&world.env(), "acme", Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
}

/// A link at `vendors` is refused before global.toml is written.
#[test]
fn remove_with_a_link_at_vendors_writes_nothing() {
    let mut world = World::new("remove-link");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();
    let vendors = world.data.join(super::super::VENDORS_DIR);
    let moved = world.base.join("moved");
    fs::rename(&vendors, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &vendors).unwrap();
    let err = remove_with(&world.env(), "acme", Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("does not follow a link"),
        "{err:#}"
    );
    assert_eq!(world.global_toml().unwrap(), before);
}

#[test]
fn a_data_directory_inside_the_project_is_refused() {
    let mut world = World::new("inside");
    world.vendor("acme", ACME, &[kfmt()]);
    let project = world.base.join("project");
    fs::create_dir_all(&project).unwrap();
    world.data = project.join("data/lunar");
    world.project = Some(project.clone());
    let err = world.add(&["acme"], Some(&Answer::new(true))).unwrap_err();
    assert!(
        format!("{err:#}").contains("is inside the project"),
        "{err:#}"
    );
    assert!(!world.data.exists());
}

#[test]
fn an_index_pin_other_than_the_tag_is_refused() {
    let mut world = World::new("pin");
    world.repo(ACME, &files("acme", "", &[kfmt()]));
    let first = world.commit(ACME, "first again");
    world.change(
        ACME,
        &[("p/kfmt/run.sh".to_string(), "#!/bin/sh\necho\n".to_string())],
    );
    world.tag(ACME, "v1");
    world.publish("acme", ACME, row("v1", &first, Kind::Plugins));
    let yes = Answer::new(true);
    let err = world.add(&["acme"], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert!(yes.shown().is_empty());
    assert!(world.global_toml().is_none());
}

#[test]
fn a_tag_of_the_bare_repository_that_points_elsewhere_is_kept() {
    let mut world = World::new("tag-elsewhere");
    world.vendor("acme", ACME, &[kfmt()]);
    // The bare repository has tag v1 at another commit.
    drop(Store::exclusive_in(world.data.clone(), None).unwrap());
    let repo = world.repository(ACME);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--bare", "--template="]);
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(repo.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    let elsewhere = world.base.join("elsewhere");
    write(&elsewhere, "a", "a");
    git(&elsewhere, &["init", "-q", "-b", "main"]);
    git(&elsewhere, &["add", "-A"]);
    git(&elsewhere, &["commit", "-q", "-m", "a"]);
    git(
        &elsewhere,
        &["push", "-q", repo.to_str().unwrap(), "HEAD:refs/tags/v1"],
    );
    let other = git(&elsewhere, &["rev-parse", "HEAD"]);

    let err = world.add(&["acme"], Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(other.as_str()));
    assert!(world.global_toml().is_none());
}

#[test]
fn a_plugin_with_hooks_gets_no_row_and_says_why() {
    let mut world = World::new("hooks");
    world.vendor(
        "acme",
        ACME,
        &[
            kfmt(),
            (
                "khook",
                plugin("khook", &["khook"], &[], "hooks = [\"plan\"]"),
            ),
        ],
    );
    let yes = Answer::new(true);
    let report = world.add(&["acme"], Some(&yes)).unwrap();
    assert!(
        yes.shown()
            .contains("not usable: plugin khook: it has build hooks"),
        "{}",
        yes.shown()
    );
    let unusable = &report.vendors[0].unusable;
    assert_eq!(unusable.len(), 1);
    assert_eq!(unusable[0].name, "khook");
    assert!(unusable[0].reason.contains("build hooks"));
    let names: Vec<String> = world
        .document()
        .plugin
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, vec!["kfmt".to_string()]);
}

#[test]
fn a_plugin_with_a_bin_entry_gets_no_row() {
    let mut world = World::new("bin");
    let text = plugin("kbin", &["kbin"], &[], "").replace("exec = [\"run.sh\"]", "bin = \"kbin\"");
    world.vendor("acme", ACME, &[kfmt(), ("kbin", text)]);
    let yes = Answer::new(true);
    let report = world.add(&["acme"], Some(&yes)).unwrap();
    assert!(
        yes.shown()
            .contains("not usable: plugin kbin: its entry is bin"),
        "{}",
        yes.shown()
    );
    let unusable = &report.vendors[0].unusable;
    assert_eq!(unusable.len(), 1);
    assert_eq!(unusable[0].name, "kbin");
    let names: Vec<String> = world
        .document()
        .plugin
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, vec!["kfmt".to_string()]);
}

#[test]
fn rows_changed_while_the_terminal_asks_are_not_overwritten() {
    let mut world = World::new("snapshot");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    world.release(
        "acme",
        ACME,
        "v2",
        &[("kfmt", plugin("kfmt", &["kfmt", "kcheck"], &["vendor"], ""))],
    );
    // While the update asks, another command changes acme's rows.
    let data = world.data.clone();
    let mut changed = world.document();
    changed.plugin[0].reads = vec!["vendor".to_string(), "lunar".to_string()];
    let expected = changed.clone();
    let yes = Answer::with(true, move || {
        let store = Store::exclusive_in(data.clone(), None).unwrap();
        store.save(&changed).unwrap();
    });
    let err = world.update(&[], Some(&yes)).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(format!("{err:#}").contains("changed meanwhile"), "{err:#}");
    assert_eq!(world.document(), expected);
}

#[test]
fn an_update_restores_a_missing_bare_repository_or_tag() {
    let mut world = World::new("repair");
    let commit = world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();

    // The bare repository is gone: imported again, without asking, and
    // global.toml stays as it is.
    remove_tree(&world.repository(ACME)).unwrap();
    let report = world.update(&["acme"], None).unwrap();
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(commit.as_str()));
    assert!(report.written.is_empty());
    assert!(!report.vendors[0].changed);
    assert!(
        report.notes.iter().any(|n| n.contains("imported again")),
        "{:?}",
        report.notes
    );
    assert_eq!(world.global_toml().unwrap(), before);

    // The tag is gone.
    world.untag(ACME, "v1");
    assert_eq!(world.bare_tag(ACME, "v1"), None);
    world.update(&[], None).unwrap();
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(commit.as_str()));
    assert_eq!(world.global_toml().unwrap(), before);

    // Then nothing is left to do.
    let report = world.update(&[], None).unwrap();
    assert!(report.notes.iter().any(|n| n.contains("up to date")));
}

#[test]
fn an_update_refuses_a_tag_at_another_commit() {
    let mut world = World::new("repair-elsewhere");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let before = world.global_toml().unwrap();
    let other = world.tag_elsewhere(ACME, "v1");
    let err = world.update(&["acme"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(other.as_str()));
    assert_eq!(world.global_toml().unwrap(), before);
}

#[test]
fn a_batch_update_restores_the_tag_of_an_unchanged_vendor() {
    let mut world = World::new("repair-batch");
    world.vendor("acme", ACME, &[kfmt()]);
    let first = world.vendor(
        "other",
        OTHER,
        &[("kother", plugin("kother", &["kother"], &[], ""))],
    );
    world
        .add(&["acme", "other"], Some(&Answer::new(true)))
        .unwrap();
    // acme moves to another commit; other keeps its release, but lost its
    // tag.
    world.change(
        ACME,
        &[("p/kfmt/run.sh".to_string(), "#!/bin/sh\necho\n".to_string())],
    );
    let v2 = world.tag(ACME, "v2");
    world.publish("acme", ACME, row("v2", &v2, Kind::Plugins));
    world.untag(OTHER, "v1");
    let report = world.update(&[], None).unwrap();
    assert_eq!(report.written.len(), 1);
    assert_eq!(world.document().vendor[0].tag, "v2");
    assert_eq!(world.bare_tag(OTHER, "v1").as_deref(), Some(first.as_str()));

    // A tag at another commit stops the batch before anything is written.
    let before = world.global_toml().unwrap();
    world.release("acme", ACME, "v3", &[kfmt()]);
    world.tag_elsewhere(OTHER, "v1");
    let err = world.update(&[], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert_eq!(world.global_toml().unwrap(), before);
    assert_eq!(world.bare_tag(ACME, "v3"), None);
}

#[test]
fn a_vendor_of_the_batch_changed_while_the_terminal_asks_is_not_overwritten() {
    let mut world = World::new("snapshot-batch");
    world.vendor("acme", ACME, &[kfmt()]);
    world.vendor(
        "other",
        OTHER,
        &[("kother", plugin("kother", &["kother"], &[], ""))],
    );
    world
        .add(&["acme", "other"], Some(&Answer::new(true)))
        .unwrap();
    // acme asks; other is up to date.
    world.release(
        "acme",
        ACME,
        "v2",
        &[("kfmt", plugin("kfmt", &["kfmt", "kcheck"], &["vendor"], ""))],
    );
    let data = world.data.clone();
    let mut changed = world.document();
    let at = changed
        .plugin
        .iter()
        .position(|p| p.name == "kother")
        .unwrap();
    changed.plugin[at].reads = vec!["lunar".to_string()];
    let mut removed = world.document();
    removed.vendor.retain(|v| v.id != "other");
    removed.plugin.retain(|p| p.vendor() != "other");
    for meanwhile in [changed, removed] {
        let expected = meanwhile.clone();
        let saved = world.global_toml().unwrap();
        let data = data.clone();
        let yes = Answer::with(true, move || {
            let store = Store::exclusive_in(data.clone(), None).unwrap();
            store.save(&meanwhile).unwrap();
        });
        let err = world.update(&[], Some(&yes)).unwrap_err();
        assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
        assert!(format!("{err:#}").contains("changed meanwhile"), "{err:#}");
        assert!(format!("{err:#}").contains("other"), "{err:#}");
        assert_eq!(world.document(), expected);
        assert_eq!(world.bare_tag(ACME, "v2"), None);
        fs::write(world.data.join(FILE), saved).unwrap();
    }
}

/// A vendor removed while update fetches is not reported up to date,
/// whether update names it or updates every vendor.
#[test]
fn an_update_with_nothing_to_do_checks_the_rows_again() {
    let mut world = World::new("removed-meanwhile");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    let saved = world.global_toml().unwrap();
    for ids in [vec!["acme".to_string()], Vec::new()] {
        let data = world.data.clone();
        let mut env = world.env();
        env.meanwhile = Some(Box::new(move || {
            let store = Store::exclusive_in(data.clone(), None).unwrap();
            store.save(&Document::new()).unwrap();
        }));
        let options = UpdateOptions {
            ids,
            ..UpdateOptions::default()
        };
        let err = update_with(&env, &options, None).unwrap_err();
        assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
        assert!(format!("{err:#}").contains("changed meanwhile"), "{err:#}");
        assert!(world.document().vendor.is_empty());
        fs::write(world.data.join(FILE), &saved).unwrap();
    }
}

#[test]
fn a_failed_import_after_another_says_what_was_written() {
    let mut world = World::new("partial");
    let acme = world.vendor("acme", ACME, &[kfmt()]);
    world.vendor(
        "other",
        OTHER,
        &[("kother", plugin("kother", &["kother"], &[], ""))],
    );
    // other's bare repository has its tag at another commit, so its
    // import fails after acme's.
    drop(Store::exclusive_in(world.data.clone(), None).unwrap());
    let repo = world.repository(OTHER);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--bare", "--template="]);
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(repo.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    world.tag_elsewhere(OTHER, "v1");
    let err = world
        .add(&["acme", "other"], Some(&Answer::new(true)))
        .unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    let text = format!("{err:#}");
    assert!(!text.contains("nothing was written"), "{text}");
    assert!(text.contains("global.toml was not changed"), "{text}");
    assert!(text.contains("tag v1 of acme"), "{text}");
    assert!(
        text.contains(&world.repository(ACME).display().to_string()),
        "{text}"
    );
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(acme.as_str()));
    assert!(world.global_toml().is_none());
}

/// A tag that the import wrote but could not confirm counts among what
/// was written.
#[test]
fn a_tag_written_but_not_confirmed_is_named_in_the_error() {
    let mut world = World::new("unconfirmed-tag");
    let commit = world.vendor("acme", ACME, &[kfmt()]);
    let env = world.env();
    let mut notes = Vec::new();
    let catalog = env.official(&mut notes).unwrap();
    let vendor = catalog.find("acme").unwrap();
    let release = installable(vendor, None, false, &mut notes).unwrap();
    let mut candidate = Candidate {
        id: "acme".to_string(),
        index: vendor.index.clone(),
        url: vendor.url.clone(),
        release,
        previous: None,
    };
    let found = read_release(&env, &candidate).unwrap();
    // The check after the fetch expects another commit than the fetch
    // wrote.
    candidate.release.commit = "0".repeat(40);
    let store = env.exclusive().unwrap();
    let err = import_release(&env, &store, &candidate, &found.fetched, &[]).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    let text = format!("{err:#}");
    assert!(!text.contains("no bare repository took"), "{text}");
    assert!(text.contains("tag v1 of acme"), "{text}");
    assert!(text.contains("not confirmed"), "{text}");
    assert_eq!(world.bare_tag(ACME, "v1").as_deref(), Some(commit.as_str()));
}

#[test]
fn the_command_to_run_again_keeps_the_flags_that_chose_the_release() {
    let mut world = World::new("retry");
    world.vendor("acme", ACME, &[kfmt()]);
    let options = AddOptions {
        requests: vec![AddRequest::parse("acme@v1").unwrap()],
        allow_yanked: true,
    };
    let retry = vec!["lunar vendor add --global acme@v1 --allow-yanked".to_string()];
    let err = add_with(&world.env(), &options, None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(error_report(&err).next, retry);
    let err = add_with(&world.env(), &options, Some(&Answer::new(false))).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert_eq!(error_report(&err).next, retry);

    add_with(&world.env(), &options, Some(&Answer::new(true))).unwrap();
    world.release(
        "acme",
        ACME,
        "v2",
        &[("kfmt", plugin("kfmt", &["kfmt", "kcheck"], &[], ""))],
    );
    let options = UpdateOptions {
        ids: vec!["acme".to_string()],
        tag: Some("v2".to_string()),
        allow_yanked: true,
    };
    let retry = vec!["lunar vendor update --global acme --tag v2 --allow-yanked".to_string()];
    let err = update_with(&world.env(), &options, None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(error_report(&err).next, retry);
    let err = update_with(&world.env(), &options, Some(&Answer::new(false))).unwrap_err();
    assert_eq!(code(&err), "trust.declined", "{err:#}");
    assert_eq!(error_report(&err).next, retry);
}

#[test]
fn show_names_the_tag_when_an_untagged_update_would_pick_another_release() {
    let mut world = World::new("show-tag");
    world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    world.release("acme", ACME, "v2", &[kfmt()]);
    world.env().official(&mut Vec::new()).unwrap();
    let shown = show_with(&world.env()).unwrap();
    assert_eq!(shown.vendors[0].newer.as_deref(), Some("v2"));
    assert!(
        shown.notes[0].ends_with(": lunar vendor update --global acme"),
        "{:?}",
        shown.notes
    );

    // v3 requires another vendor: an untagged update would pick it and
    // refuse it, so the note names v2.
    world.change(
        ACME,
        &[(
            "vendor.toml".to_string(),
            vendor_toml("acme", "requires = [\"lunar\"]\n", &["kfmt"]),
        )],
    );
    let v3 = world.tag(ACME, "v3");
    let mut release = row("v3", &v3, Kind::Plugins);
    release.requires = vec![VendorDep::Hard("lunar".to_string())];
    world.publish("acme", ACME, release);
    world.env().official(&mut Vec::new()).unwrap();
    let shown = show_with(&world.env()).unwrap();
    assert_eq!(shown.vendors[0].newer.as_deref(), Some("v2"));
    assert!(
        shown.notes[0].ends_with(": lunar vendor update --global acme --tag v2"),
        "{:?}",
        shown.notes
    );
}

/// An index that lists the installed URL under another ID gives no
/// update hint: update looks the vendor up by its installed ID.
#[test]
fn show_gives_no_hint_when_the_index_lists_the_url_under_another_id() {
    let mut world = World::new("show-renamed");
    let v1 = world.vendor("acme", ACME, &[kfmt()]);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    for dir in ["vendors", "derived"] {
        fs::remove_file(world.official.join(format!("{dir}/acme.toml"))).unwrap();
    }
    world.publish("tools", ACME, row("v1", &v1, Kind::Plugins));
    world.release("tools", ACME, "v2", &[kfmt()]);
    world.env().official(&mut Vec::new()).unwrap();
    let shown = show_with(&world.env()).unwrap();
    assert_eq!(shown.vendors[0].newer, None);
    let notes = shown.notes.join("\n");
    assert!(!notes.contains("newer release"), "{notes}");
    assert!(notes.contains("tools"), "{notes}");
    let err = world.update(&["acme"], None).unwrap_err();
    assert_eq!(code(&err), "index.not_found", "{err:#}");
}

#[test]
fn tag_takes_one_vendor() {
    let world = World::new("tag-one");
    let options = UpdateOptions {
        ids: Vec::new(),
        tag: Some("v1".to_string()),
        allow_yanked: false,
    };
    let err = update_with(&world.env(), &options, None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
}
