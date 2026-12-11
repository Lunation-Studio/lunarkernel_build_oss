// SPDX-License-Identifier: Apache-2.0
//! The index cache and the catalog against local repositories that stand
//! in for the index URLs ([`Remotes`]).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::cache::{self, Cache};
use super::catalog::{self, Catalog, Mode, Source, State};
use super::format::{Derived, DerivedPlugin, DerivedRelease, Entry, EntryKind, Kind, Release};
use super::tests::{git, write};
use super::*;
use crate::infra::error::error_report;
use crate::infra::home::remove_tree;
use crate::plugin::Permission;
use crate::plugin::api::Stage;

const INDEX: &str = "schema = 1\nhosts = [\n  \"github.com\",\n]\n";
pub(crate) const ACME_INDEX: &str = "https://github.com/lunar-example/acme-index";
const TOOLS_URL: &str = "https://github.com/lunar-example/tools";
const OTHER_URL: &str = "https://github.com/lunar-example/other-tools";

/// A commit ID for a derived row: the tests read no release.
fn commit(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

fn plugin(name: &str, summary: &str, commands: &[&str], hooks: &[Stage]) -> DerivedPlugin {
    DerivedPlugin {
        name: name.to_string(),
        vendor: None,
        version: "1".to_string(),
        summary: summary.to_string(),
        permission: Permission::Sandbox,
        entry: Some(EntryKind::Exec),
        hooks: hooks.to_vec(),
        table: None,
        keys: Vec::new(),
        commands: commands.iter().map(ToString::to_string).collect(),
        reads: Vec::new(),
        data: Vec::new(),
        requires: Vec::new(),
    }
}

/// One release of an entry: its tag, commit and yank reason.
pub(crate) struct Rel<'a> {
    pub(crate) tag: &'a str,
    pub(crate) commit: String,
    pub(crate) yanked: Option<&'a str>,
    pub(crate) lunar: Option<&'a str>,
}

pub(crate) fn rel(tag: &str, n: u8) -> Rel<'_> {
    Rel {
        tag,
        commit: commit(n),
        yanked: None,
        lunar: Some("0.1"),
    }
}

/// A local repository standing in for an index URL.
pub(crate) struct Index {
    pub(crate) work: PathBuf,
}

impl Index {
    /// Writes `vendors/<id>.toml` and `derived/<id>.toml` for a vendor
    /// without features with one plugin.
    pub(crate) fn entry(&self, id: &str, url: &str, releases: &[Rel]) -> &Self {
        let entry = Entry {
            schema: 1,
            id: id.to_string(),
            url: url.to_string(),
            owners: vec!["someone".to_string()],
            releases: releases
                .iter()
                .map(|r| Release {
                    tag: r.tag.to_string(),
                    yanked: r.yanked.map(ToString::to_string),
                })
                .collect(),
        };
        let derived = Derived {
            schema: 1,
            id: id.to_string(),
            releases: releases
                .iter()
                .map(|r| DerivedRelease {
                    tag: r.tag.to_string(),
                    commit: r.commit.clone(),
                    kind: Kind::Plugins,
                    name: format!("{id} name"),
                    description: Some(format!("Tools of {id}")),
                    license: "MIT".to_string(),
                    lunar: r.lunar.map(ToString::to_string),
                    namespace: None,
                    branches: Vec::new(),
                    requires: Vec::new(),
                    members: Vec::new(),
                    rust: false,
                    plugins: vec![plugin(
                        &format!("{id}-probe"),
                        "Probes the kernel",
                        &["probe"],
                        &[Stage::Plan],
                    )],
                })
                .collect(),
        };
        write(
            &self.work,
            &format!("vendors/{id}.toml"),
            &toml::to_string(&entry).unwrap(),
        );
        write(
            &self.work,
            &format!("derived/{id}.toml"),
            &derived.render().unwrap(),
        );
        self
    }

    fn write(&self, path: &str, text: &str) -> &Self {
        write(&self.work, path, text);
        self
    }

    /// Commits everything and pushes it to main.
    pub(crate) fn push(&self) -> String {
        git(&self.work, &["add", "-A"]);
        git(
            &self.work,
            &["commit", "-q", "--allow-empty", "-m", "index"],
        );
        git(
            &self.work,
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        );
        git(&self.work, &["rev-parse", "HEAD"])
    }
}

pub(crate) struct Fixture {
    pub(crate) dir: PathBuf,
    pub(crate) tmp: PathBuf,
    pub(crate) cache: Cache,
    pub(crate) remotes: Remotes,
}

impl Fixture {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lunar-catalog-{name}-{}", std::process::id()));
        let _ = remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self {
            tmp: dir.join("tmp"),
            cache: Cache::at(dir.join("cache/lunar/index")),
            dir,
            remotes: Remotes::default(),
        }
    }

    /// An index that `url` stands for, with `index.toml`.
    pub(crate) fn index(&mut self, url: &str, name: &str) -> Index {
        let bare = self.dir.join("remotes").join(format!("{name}.git"));
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let work = self.dir.join("work").join(name);
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        self.remotes
            .map
            .insert(url.to_string(), format!("file://{}", bare.display()));
        let index = Index { work };
        index.write(INDEX_FILE, INDEX);
        index
    }

    pub(crate) fn load(&self, sources: &[Source], mode: Mode) -> Catalog {
        catalog::load_with(sources, &self.cache, mode, &self.tmp, &self.remotes).unwrap()
    }
}

/// The official index, then `acme`.
fn both() -> Vec<Source> {
    catalog::sources(&[crate::config::IndexEntry {
        name: "acme".to_string(),
        url: ACME_INDEX.to_string(),
    }])
}

fn code(err: &anyhow::Error) -> &'static str {
    error_report(err).code
}

#[test]
fn update_fetches_main_and_offline_reads_what_it_fetched() {
    let mut fixture = Fixture::new("update");
    let index = fixture.index(OFFICIAL_INDEX, "official");
    index.entry("tools", TOOLS_URL, &[rel("v1", 1)]);
    let first = index.push();
    let sources = catalog::sources(&[]);
    let catalog = fixture.load(&sources, Mode::Update);
    let official = &catalog.indexes[0];
    assert_eq!(official.state, State::Updated, "{official:?}");
    assert_eq!(official.commit.as_deref(), Some(first.as_str()));
    assert!(official.fetched.as_deref().unwrap().ends_with('Z'));
    assert_eq!(official.entries, 1);
    assert_eq!(catalog.vendors[0].listing().to_string(), "lunar/tools");
    // The cache is lunar's user's alone, and keyed by the URL.
    let key = cache::key(OFFICIAL_INDEX).unwrap();
    assert_eq!(key.len(), 32);
    assert_eq!(key, cache::key(&format!("{OFFICIAL_INDEX}.git")).unwrap());
    let repo = fixture.cache.path().join(&key);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(fixture.cache.path()), 0o700);
    assert_eq!(mode(&fixture.dir.join("cache/lunar")), 0o700);
    assert_eq!(mode(&repo), 0o700);
    assert!(repo.join("HEAD").is_file());
    assert!(!repo.join("hooks").exists(), "made without templates");
    let record = fs::read_to_string(fixture.cache.path().join(format!("{key}.toml"))).unwrap();
    assert!(
        record.contains("url = \"github.com/Lunation-Studio/lunarkernel_index_oss\""),
        "{record}"
    );

    // A new commit of the index is read only once it is fetched.
    index.entry("tools", TOOLS_URL, &[rel("v1", 1), rel("v2", 2)]);
    let second = index.push();
    let offline = fixture.load(&sources, Mode::Offline);
    assert_eq!(offline.indexes[0].state, State::Cached);
    assert_eq!(offline.indexes[0].commit.as_deref(), Some(first.as_str()));
    assert_eq!(offline.vendors[0].releases.len(), 1);
    let updated = fixture.load(&sources, Mode::Update);
    assert_eq!(updated.indexes[0].commit.as_deref(), Some(second.as_str()));
    assert_eq!(updated.vendors[0].latest().unwrap().tag, "v2");
    // Each fetch makes a new repository: the old commit is gone, and
    // nothing is left aside.
    let has = |commit: &str| {
        Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "cat-file", "-e"])
            .arg(format!("{commit}^{{commit}}"))
            .status()
            .unwrap()
            .success()
    };
    assert!(has(&second));
    assert!(!has(&first));
    let mut names: Vec<String> = fs::read_dir(fixture.cache.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [key.clone(), format!("{key}.toml"), "lock".to_string()]
    );
}

/// A user whose umask is 0002 gets a cache that only they may write, and
/// lunar reads it: run in a child with that umask.
#[test]
fn a_cache_made_under_umask_0002_is_private_and_read() {
    const CHILD: &str = "LUNAR_TEST_CATALOG_UMASK_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut fixture = Fixture::new("child-umask");
        fixture
            .index(OFFICIAL_INDEX, "official")
            .entry("tools", TOOLS_URL, &[rel("v1", 1)])
            .push();
        let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
        assert_eq!(catalog.indexes[0].state, State::Updated, "{catalog:?}");
        let repo = fixture
            .cache
            .path()
            .join(cache::key(OFFICIAL_INDEX).unwrap());
        for dir in [repo.as_path(), fixture.cache.path()] {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
        let offline = fixture.load(&catalog::sources(&[]), Mode::Offline);
        assert_eq!(offline.indexes[0].state, State::Cached);
        return;
    }
    let output = Command::new("sh")
        .args(["-c", "umask 0002 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "index::catalog_tests::a_cache_made_under_umask_0002_is_private_and_read",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
}

#[test]
fn the_cache_is_outside_the_project_and_below_no_directory_others_may_write() {
    let fixture = Fixture::new("open");
    let project = fixture.dir.join("project");
    fs::create_dir_all(&project).unwrap();
    let refused = |dir: PathBuf, project: Option<&Path>, says: &str| {
        let err = Cache::open_in(dir, project).unwrap_err();
        assert_eq!(code(&err), "index.unavailable");
        assert!(format!("{err:#}").contains(says), "{err:#}");
    };
    refused(
        project.join("cache/lunar/index"),
        Some(&project),
        "inside the project",
    );
    // Also through a link that leads into it.
    std::os::unix::fs::symlink(&project, fixture.dir.join("link")).unwrap();
    refused(
        fixture.dir.join("link/cache/lunar/index"),
        Some(&project),
        "inside the project",
    );
    Cache::open_in(fixture.dir.join("cache/lunar/index"), Some(&project)).unwrap();
    // A directory on the way that others may write, unless it is sticky.
    let shared = fixture.dir.join("shared");
    fs::create_dir_all(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    refused(shared.join("lunar/index"), None, "others may write it");
    refused(
        shared.join("cache/lunar/index"),
        None,
        "another user could replace the cache",
    );
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    Cache::open_in(shared.join("lunar/index"), None).unwrap();
}

#[test]
fn a_link_in_place_of_the_lunar_directory_is_not_followed() {
    let mut fixture = Fixture::new("link");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    let elsewhere = fixture.dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(fixture.dir.join("cache")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, fixture.dir.join("cache/lunar")).unwrap();
    let err = catalog::load_with(
        &catalog::sources(&[]),
        &fixture.cache,
        Mode::Update,
        &fixture.tmp,
        &fixture.remotes,
    )
    .unwrap_err();
    assert_eq!(code(&err), "index.unavailable");
    assert!(!elsewhere.join("index").exists(), "made through the link");
}

#[test]
fn a_second_update_waits_for_the_lock() {
    let mut fixture = Fixture::new("lock");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    let sources = catalog::sources(&[]);
    fixture.load(&sources, Mode::Update);
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.cache.path().join("lock"))
        .unwrap();
    held.lock().unwrap();
    std::thread::scope(|scope| {
        let update = scope.spawn(|| fixture.load(&sources, Mode::Update));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !update.is_finished(),
            "the update did not wait for the lock"
        );
        drop(held);
        let catalog = update.join().unwrap();
        assert_eq!(catalog.indexes[0].state, State::Updated);
    });
    // Reading takes no lock.
    let held = fs::File::open(fixture.cache.path().join("lock")).unwrap();
    held.lock().unwrap();
    assert_eq!(
        fixture.load(&sources, Mode::Offline).indexes[0].state,
        State::Cached
    );
}

#[test]
fn the_record_and_the_lunar_directory_are_checked_too() {
    let mut fixture = Fixture::new("record");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    let sources = catalog::sources(&[]);
    fixture.load(&sources, Mode::Update);
    let offline_err = |fixture: &Fixture| {
        catalog::load_with(
            &sources,
            &fixture.cache,
            Mode::Offline,
            &fixture.tmp,
            &fixture.remotes,
        )
        .unwrap_err()
    };
    let record = fixture
        .cache
        .path()
        .join(format!("{}.toml", cache::key(OFFICIAL_INDEX).unwrap()));
    fs::set_permissions(&record, fs::Permissions::from_mode(0o666)).unwrap();
    let err = offline_err(&fixture);
    assert_eq!(code(&err), "index.unavailable");
    assert!(format!("{err:#}").contains("may write it"), "{err:#}");
    assert_eq!(
        error_report(&err).next,
        [format!("ls -ld {}", record.display())]
    );
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    // A record of another URL gives no time.
    let text = fs::read_to_string(&record).unwrap();
    fs::write(&record, text.replace("lunarkernel_index_oss", "other")).unwrap();
    let catalog = fixture.load(&sources, Mode::Offline);
    assert_eq!(catalog.indexes[0].state, State::Cached);
    assert_eq!(catalog.indexes[0].fetched, None);
    // The directory above the cache directory.
    let lunar = fixture.dir.join("cache/lunar");
    fs::set_permissions(&lunar, fs::Permissions::from_mode(0o777)).unwrap();
    let err = offline_err(&fixture);
    assert_eq!(code(&err), "index.unavailable");
    assert!(format!("{err:#}").contains("may write it"), "{err:#}");
}

#[test]
fn an_index_without_main_is_not_fetched() {
    let mut fixture = Fixture::new("no-main");
    let index = fixture.index(OFFICIAL_INDEX, "official");
    index.entry("tools", TOOLS_URL, &[rel("v1", 1)]);
    git(&index.work, &["add", "-A"]);
    git(&index.work, &["commit", "-q", "-m", "index"]);
    git(
        &index.work,
        &["push", "-q", "origin", "HEAD:refs/heads/master"],
    );
    let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
    assert_eq!(catalog.indexes[0].state, State::Unavailable);
    assert_eq!(
        catalog.indexes[0].reason.as_deref(),
        Some("the repository has no main branch")
    );
    // Nothing is left of the attempt.
    let names: Vec<_> = fs::read_dir(fixture.cache.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["lock"]);
}

#[test]
fn update_exits_4_only_for_an_index_it_fetched_that_does_not_load() {
    let mut fixture = Fixture::new("exit");
    let index = fixture.index(OFFICIAL_INDEX, "official");
    index.entry("tools", TOOLS_URL, &[rel("v1", 1)]);
    index.push();
    let sources = catalog::sources(&[]);
    assert_eq!(fixture.load(&sources, Mode::Update).update_exit_code(), 0);
    index.write(INDEX_FILE, "schema = 2\n");
    index.push();
    let catalog = fixture.load(&sources, Mode::Update);
    assert_eq!(catalog.indexes[0].state, State::Invalid);
    assert_eq!(catalog.update_exit_code(), 4);
    // The fetch fails and the cache does not load: a fetch failure, with
    // both reasons.
    fixture.remotes.map.clear();
    let catalog = fixture.load(&sources, Mode::Update);
    let state = &catalog.indexes[0];
    assert_eq!(state.state, State::Invalid);
    assert!(state.fetch_failed);
    let reason = state.reason.as_deref().unwrap();
    assert!(
        reason.starts_with("the repository could not be reached; its cache is not read: "),
        "{reason}"
    );
    assert_eq!(catalog.update_exit_code(), 1);
    // One index fetched, one not.
    let mut fixture = Fixture::new("exit-two");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    assert_eq!(fixture.load(&both(), Mode::Update).update_exit_code(), 1);
}

#[test]
fn without_a_cache_offline_is_unavailable_and_a_failed_fetch_reads_the_cache() {
    let mut fixture = Fixture::new("unavailable");
    let sources = both();
    let catalog = fixture.load(&sources, Mode::Offline);
    assert!(
        catalog
            .indexes
            .iter()
            .all(|i| i.state == State::Unavailable),
        "{:?}",
        catalog.indexes
    );
    let err = catalog.require_read().unwrap_err();
    assert_eq!(code(&err), "index.unavailable");
    assert_eq!(error_report(&err).exit_code, 1);
    assert!(
        format!("{err:#}").contains("index acme: it is not in the cache"),
        "{err:#}"
    );

    let acme = fixture.index(ACME_INDEX, "acme");
    acme.entry("tools", TOOLS_URL, &[rel("v1", 1)]);
    acme.push();
    let catalog = fixture.load(&sources, Mode::Update);
    // The official index is not reachable in the tests.
    assert_eq!(catalog.indexes[0].state, State::Unavailable);
    assert_eq!(
        catalog.indexes[0].reason.as_deref(),
        Some("the repository could not be reached")
    );
    assert_eq!(catalog.indexes[1].state, State::Updated);
    catalog.require_read().unwrap();
    // acme goes away: its cache is read, with the reason.
    fixture.remotes.map.clear();
    let catalog = fixture.load(&sources, Mode::Update);
    assert_eq!(catalog.indexes[1].state, State::Cached);
    assert!(catalog.indexes[1].reason.is_some());
    assert_eq!(catalog.vendors.len(), 1);
    // `index/<id>` of an index that was not read.
    let err = catalog.find("lunar/tools").unwrap_err();
    assert_eq!(code(&err), "index.unavailable");
}

#[test]
fn a_file_that_breaks_a_rule_skips_only_its_entry() {
    let mut fixture = Fixture::new("skip");
    let index = fixture.index(OFFICIAL_INDEX, "official");
    index
        .entry("good", TOOLS_URL, &[rel("v1", 1)])
        .entry("edited", OTHER_URL, &[rel("v1", 2)])
        .entry(
            "unknown",
            "https://github.com/lunar-example/unknown",
            &[rel("v1", 3)],
        )
        .entry(
            "tags",
            "https://github.com/lunar-example/tags",
            &[rel("v1", 4)],
        )
        .entry(
            "host",
            "https://gitlab.com/lunar-example/host",
            &[rel("v1", 5)],
        );
    let edited = fs::read_to_string(index.work.join("derived/edited.toml")).unwrap();
    index.write("derived/edited.toml", &edited.replace("  tag", " tag"));
    let unknown = fs::read_to_string(index.work.join("vendors/unknown.toml")).unwrap();
    index.write(
        "vendors/unknown.toml",
        &format!("{unknown}color = \"red\"\n"),
    );
    let tags = fs::read_to_string(index.work.join("vendors/tags.toml")).unwrap();
    index.write("vendors/tags.toml", &tags.replace("\"v1\"", "\"v9\""));
    index.push();
    let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
    let ids: Vec<&str> = catalog.vendors.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(ids, ["good"]);
    let state = &catalog.indexes[0];
    assert_eq!(state.state, State::Updated);
    assert_eq!(state.entries, 1);
    for file in [
        "derived/edited.toml",
        "vendors/unknown.toml",
        "derived/tags.toml",
        "vendors/host.toml",
    ] {
        assert!(
            state.problems.iter().any(|p| p.file == file),
            "{file}: {:?}",
            state.problems
        );
    }

    // An index.toml of a newer schema: the index is not read at all.
    index.write(INDEX_FILE, "schema = 2\n");
    index.push();
    let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
    assert_eq!(catalog.indexes[0].state, State::Invalid);
    assert!(
        catalog.indexes[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("unsupported schema 2"),
        "{:?}",
        catalog.indexes[0]
    );
    assert!(catalog.vendors.is_empty());
    assert_eq!(
        code(&catalog.require_read().unwrap_err()),
        "index.unavailable"
    );
}

#[test]
fn one_id_of_two_repositories_needs_its_index() {
    let mut fixture = Fixture::new("ambiguous");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    fixture
        .index(ACME_INDEX, "acme")
        .entry("tools", OTHER_URL, &[rel("v1", 2)])
        .push();
    let catalog = fixture.load(&both(), Mode::Update);
    let err = catalog.find("tools").unwrap_err();
    assert_eq!(code(&err), "index.ambiguous");
    let report = error_report(&err);
    assert_eq!(
        report.next,
        [
            "lunar vendor info lunar/tools",
            "lunar vendor info acme/tools"
        ]
    );
    assert_eq!(catalog.find("acme/tools").unwrap().url, OTHER_URL);
    assert_eq!(catalog.find("lunar/tools").unwrap().url, TOOLS_URL);
    assert_eq!(
        code(&catalog.find("nothing").unwrap_err()),
        "index.not_found"
    );
    assert_eq!(
        code(&catalog.find("acme/nothing").unwrap_err()),
        "index.not_found"
    );
    assert_eq!(
        code(&catalog.find("other/tools").unwrap_err()),
        "index.not_found"
    );
}

#[test]
fn indexes_of_one_url_confirm_the_first_and_yank_for_it() {
    let mut fixture = Fixture::new("conflict");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry(
            "tools",
            TOOLS_URL,
            &[rel("v0", 1), rel("v1", 2), rel("v2", 3), rel("v3", 4)],
        )
        .push();
    // The same repository, its URL in other case and with .git, under
    // another ID: v1 pinned elsewhere, v2 yanked, v3 not listed.
    fixture
        .index(ACME_INDEX, "acme")
        .entry(
            "their-tools",
            "https://github.com/Lunar-Example/tools.git",
            &[
                rel("v0", 1),
                rel("v1", 9),
                Rel {
                    yanked: Some("breaks the build"),
                    ..rel("v2", 3)
                },
            ],
        )
        .push();
    let catalog = fixture.load(&both(), Mode::Update);
    assert_eq!(catalog.vendors.len(), 1);
    let vendor = &catalog.vendors[0];
    assert_eq!(vendor.listing().to_string(), "lunar/tools");
    assert_eq!(vendor.also[0].to_string(), "acme/their-tools");
    assert!(std::ptr::eq(catalog.find("their-tools").unwrap(), vendor));
    assert!(std::ptr::eq(
        catalog.find("acme/their-tools").unwrap(),
        vendor
    ));
    let v1 = &vendor.releases[1];
    assert_eq!(v1.conflict.as_ref().unwrap().index, "acme");
    assert_eq!(v1.conflict.as_ref().unwrap().commit, commit(9));
    let err = vendor.pick(Some("v1")).unwrap_err();
    assert_eq!(code(&err), "index.conflict");
    assert!(format!("{err:#}").contains("neither is used"), "{err:#}");
    let v2 = &vendor.releases[2];
    assert_eq!(v2.yanked.as_ref().unwrap().reason, "breaks the build");
    assert_eq!(vendor.pick(Some("v0")).unwrap().commit, commit(1));
    assert_eq!(vendor.latest().unwrap().tag, "v3");
    assert_eq!(
        code(&vendor.pick(Some("v7")).unwrap_err()),
        "index.not_found"
    );
    // The first index alone gives the releases: acme's v1 is not used even
    // without the official index.
    let alone = fixture.load(&both()[1..], Mode::Offline);
    assert_eq!(alone.vendors[0].releases[1].commit, commit(9));
}

#[test]
fn a_release_for_a_newer_lunar_is_not_chosen() {
    let mut fixture = Fixture::new("newer");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry(
            "tools",
            TOOLS_URL,
            &[
                rel("v1", 1),
                Rel {
                    lunar: Some("999.0"),
                    ..rel("v2", 2)
                },
            ],
        )
        .entry(
            "future",
            OTHER_URL,
            &[Rel {
                lunar: Some("999.0.1"),
                ..rel("v1", 3)
            }],
        )
        .push();
    let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
    let tools = catalog.find("tools").unwrap();
    assert_eq!(tools.latest().unwrap().tag, "v1");
    assert_eq!(tools.newer().unwrap().tag, "v2");
    assert_eq!(tools.releases[1].needs.as_deref(), Some("999.0"));
    let future = catalog.find("future").unwrap();
    assert!(future.latest().is_none());
    assert_eq!(future.shown().unwrap().tag, "v1");
    let err = future.pick(None).unwrap_err();
    assert_eq!(code(&err), "index.not_found");
    assert!(format!("{err:#}").contains("lunar 999.0.1"), "{err:#}");
}

#[test]
fn search_needs_every_word_in_any_field() {
    let mut fixture = Fixture::new("search");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .entry("other", OTHER_URL, &[rel("v1", 2)])
        .push();
    let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
    let ids = |words: &[&str]| -> Vec<String> {
        let words: Vec<String> = words.iter().map(ToString::to_string).collect();
        catalog
            .search(&words)
            .iter()
            .map(|v| v.id.clone())
            .collect()
    };
    assert_eq!(ids(&[]), ["other", "tools"]);
    assert_eq!(
        ids(&["TOOLS"]),
        ["other", "tools"],
        "the description of other"
    );
    assert_eq!(ids(&["of", "tools-probe"]), ["tools"]);
    assert_eq!(ids(&["probe", "OTHER"]), ["other"]);
    assert_eq!(ids(&["probe", "missing"]), Vec::<String>::new());
    let listed = crate::config::VendorEntry {
        id: "mine".to_string(),
        url: "https://github.com/LUNAR-EXAMPLE/tools/".to_string(),
        local: "../tools".to_string(),
        reference: None,
        tag: None,
    };
    let tools = catalog.find("tools").unwrap();
    assert_eq!(
        tools.listed(std::slice::from_ref(&listed)).unwrap().id,
        "mine"
    );
    assert!(tools.id_taken(std::slice::from_ref(&listed)).is_none());
    assert!(
        catalog
            .find("other")
            .unwrap()
            .listed(std::slice::from_ref(&listed))
            .is_none()
    );
    // The same ID from another URL is not listed: the ID is taken.
    let taken = crate::config::VendorEntry {
        id: "tools".to_string(),
        url: "https://example.com/tools".to_string(),
        ..listed
    };
    let entries = std::slice::from_ref(&taken);
    assert!(tools.listed(entries).is_none());
    assert_eq!(
        tools.id_taken(entries).unwrap().url,
        "https://example.com/tools"
    );
}

#[test]
fn a_cache_that_others_may_write_is_refused() {
    let mut fixture = Fixture::new("perm");
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("tools", TOOLS_URL, &[rel("v1", 1)])
        .push();
    fixture.load(&catalog::sources(&[]), Mode::Update);
    let dir = fixture.cache.path().to_path_buf();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    for mode in [Mode::Update, Mode::Offline] {
        let err = catalog::load_with(
            &catalog::sources(&[]),
            &fixture.cache,
            mode,
            &fixture.tmp,
            &fixture.remotes,
        )
        .unwrap_err();
        assert_eq!(code(&err), "index.unavailable");
        assert!(format!("{err:#}").contains("may write it"), "{err:#}");
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    // The repository of one index, too.
    let repo = dir.join(cache::key(OFFICIAL_INDEX).unwrap());
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o775)).unwrap();
    let err = catalog::load_with(
        &catalog::sources(&[]),
        &fixture.cache,
        Mode::Offline,
        &fixture.tmp,
        &fixture.remotes,
    )
    .unwrap_err();
    assert_eq!(code(&err), "index.unavailable");
    // A link in place of the cache directory is not followed.
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
    let moved = fixture.dir.join("moved");
    fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    let err = catalog::load_with(
        &catalog::sources(&[]),
        &fixture.cache,
        Mode::Offline,
        &fixture.tmp,
        &fixture.remotes,
    )
    .unwrap_err();
    assert_eq!(code(&err), "index.unavailable");
}

/// The cache asks no URL that git configuration rewrites: run in a child
/// whose global git configuration rewrites the URL that stands for the
/// index.
#[test]
fn the_cache_asks_no_rewritten_url() {
    const CHILD: &str = "LUNAR_TEST_CATALOG_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut fixture = Fixture::new("child-rewrite");
        fixture
            .index(OFFICIAL_INDEX, "official")
            .entry("tools", TOOLS_URL, &[rel("v1", 1)])
            .push();
        let catalog = fixture.load(&catalog::sources(&[]), Mode::Update);
        assert_eq!(catalog.indexes[0].state, State::Unavailable);
        assert_eq!(
            catalog.indexes[0].reason.as_deref(),
            Some("the URL is rewritten by git configuration")
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("lunar-catalog-parent-{}", std::process::id()));
    let _ = remove_tree(&dir);
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("gitconfig");
    // The child's fixture directory ends in its own process ID: rewrite
    // every URL that starts like it.
    let stand_in = std::env::temp_dir().join("lunar-catalog-child-rewrite-");
    fs::write(
        &config,
        format!(
            "[url \"file:///nonexistent/\"]\n\tinsteadOf = file://{}\n",
            stand_in.display()
        ),
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "index::catalog_tests::the_cache_asks_no_rewritten_url",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("GIT_CONFIG_GLOBAL", &config)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    let _ = remove_tree(&dir);
}
