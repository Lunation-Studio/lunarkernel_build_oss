// SPDX-License-Identifier: Apache-2.0
//! A vendor with a release `tag`: `lunar vendor lock`, the read paths,
//! `lunar vendor show` and the `index` section of `lunar check --all`,
//! with local repositories for the vendors and an index cache built from
//! local repositories that stand in for the index URLs.

use std::fs;
use std::path::{Path, PathBuf};

use super::with_cache;
use crate::build::check_all::{Section, Status, index_section};
use crate::build::index::VendorIndex;
use crate::build::vendor::{self, LockedVendorReport, VendorInput, VendorLockResult};
use crate::config::Project;
use crate::config::lock::Lock;
use crate::index::OFFICIAL_INDEX;
use crate::index::catalog::{self, Mode};
use crate::index::catalog_tests::{ACME_INDEX, Fixture, Rel};
use crate::index::tests::{git, write};
use crate::infra::error::error_report;
use crate::infra::home::{Home, remove_tree};

const EXTRAS_URL: &str = "https://github.com/lunar-example/extras";
const EXTRAS: &str = "schema = 1\nid = \"extras\"\nname = \"Extras\"\nvisibility = \"public\"\nplugins = [\"tools/extra\"]\n\n[license]\nspdx = \"Apache-2.0\"\n";

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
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

/// A project of the fixture with the `lunar` vendor at `vendor-repo` and
/// the vendor without features `extras` at `extras`, trusted up to
/// sandbox plugins, whose clone has tag `v1` on its first commit.
struct Case {
    base: PathBuf,
    root: PathBuf,
    home: Home,
    lunar: PathBuf,
    extras: PathBuf,
    /// The lunar clone stands in for the lunar vendor's URL, whose commits
    /// a lock checks on its main branch.
    remotes: crate::index::Remotes,
}

impl Case {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("lunar-vendor-tag-{name}-{}", std::process::id()));
        let _ = remove_tree(&base);
        let root = base.join("project");
        let fixture = fixture_project();
        fs::create_dir_all(&root).unwrap();
        for file in ["lunar.toml", "toolchains.toml", "trust.toml"] {
            fs::copy(fixture.join(file), root.join(file)).unwrap();
        }
        for dir in ["sources", "profiles", "releases", "boards"] {
            copy_dir(&fixture.join(dir), &root.join(dir));
        }
        // Only the lunar vendor of the fixture, at vendor-repo, and extras.
        let text = fs::read_to_string(root.join("lunar.toml")).unwrap();
        let start = text.find("\n\n  {\n    id = \"oplus\"").unwrap();
        let end = start + text[start..].find("\n]\n").unwrap();
        let text = format!("{}{}", &text[..start], &text[end..])
            .replace("../../../../lunarkernel_vendor_oss", "../vendor-repo")
            .replacen(
                "vendor = [\n",
                &format!("vendor = [\n  {{ id = \"extras\", local = \"../extras\", tag = \"v1\", url = \"{EXTRAS_URL}\" }},\n"),
                1,
            );
        fs::write(root.join("lunar.toml"), text).unwrap();
        let trust = fs::read_to_string(root.join("trust.toml")).unwrap();
        fs::write(
            root.join("trust.toml"),
            trust.replacen(
                "trusted = [\n",
                "trusted = [\n  {\n    plugins = \"sandbox\",\n    url = \"github.com/lunar-example/extras\",\n  },\n\n",
                1,
            ),
        )
        .unwrap();
        let lunar = base.join("vendor-repo");
        write(&lunar, "lunar_info/lunar_info.c", "committed\n");
        write(&lunar, "lunar_info/manifest.toml", "# spec\n");
        git(&lunar, &["init", "-q", "-b", "main"]);
        git(&lunar, &["add", "-A"]);
        git(&lunar, &["commit", "-q", "-m", "first"]);
        let extras = base.join("extras");
        write(&extras, "vendor.toml", EXTRAS);
        write(
            &extras,
            "tools/extra/plugin.toml",
            "name = \"extra\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
        );
        write(&extras, "tools/extra/run.sh", "#!/bin/sh\n");
        git(&extras, &["init", "-q", "-b", "main"]);
        git(&extras, &["add", "-A"]);
        git(&extras, &["commit", "-q", "-m", "plugins"]);
        git(&extras, &["tag", "v1"]);
        let home = Home::new(base.join("home"));
        home.ensure().unwrap();
        let mut remotes = crate::index::Remotes::default();
        remotes.stand_in(
            &Project::load(&root).unwrap().config.lunar_vendor().url,
            &lunar,
        );
        Self {
            base,
            root,
            home,
            lunar,
            extras,
            remotes,
        }
    }

    fn project(&self) -> Project {
        Project::load(&self.root).unwrap()
    }

    /// Replaces `from` with `to` in lunar.toml.
    fn edit_toml(&self, from: &str, to: &str) {
        let path = self.root.join("lunar.toml");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{from}");
        fs::write(path, text.replacen(from, to, 1)).unwrap();
    }

    fn commit(&self, repo: &Path) -> String {
        git(repo, &["rev-parse", "HEAD"])
    }

    /// A second commit of extras on main, with a second plugin.
    fn second_commit(&self) -> String {
        write(
            &self.extras,
            "vendor.toml",
            &EXTRAS.replace("[\"tools/extra\"]", "[\"tools/extra\", \"tools/more\"]"),
        );
        write(
            &self.extras,
            "tools/more/plugin.toml",
            "name = \"more\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
        );
        write(&self.extras, "tools/more/run.sh", "#!/bin/sh\n");
        git(&self.extras, &["add", "-A"]);
        git(&self.extras, &["commit", "-q", "-m", "more"]);
        self.commit(&self.extras)
    }

    fn lock(&self) -> anyhow::Result<Vec<VendorLockResult>> {
        let report = vendor::lock_with(&self.project(), &self.home, None, &self.remotes)?;
        Ok(report
            .vendors
            .into_iter()
            .filter_map(|v| match v {
                LockedVendorReport::Single(result) => Some(result),
                LockedVendorReport::Branches(_) => None,
            })
            .collect())
    }

    fn lock_text(&self) -> Option<String> {
        fs::read_to_string(self.root.join("lunar.lock")).ok()
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = remove_tree(&self.base);
    }
}

fn extras(results: &[VendorLockResult]) -> &VendorLockResult {
    results.iter().find(|r| r.id == "extras").unwrap()
}

/// An index cache in which the official index lists `url` with
/// `releases`, and `acme` (when given) lists it with its own.
fn cache(name: &str, url: &str, official: &[Rel], acme: Option<&[Rel]>) -> Fixture {
    let mut fixture = Fixture::new(&format!("tag-{name}"));
    fixture
        .index(OFFICIAL_INDEX, "official")
        .entry("extras", url, official)
        .push();
    let mut sources = catalog::sources(&[]);
    if let Some(releases) = acme {
        fixture
            .index(ACME_INDEX, "acme")
            .entry("extras", url, releases)
            .push();
        sources = acme_sources();
    }
    let loaded = fixture.load(&sources, Mode::Update);
    assert!(loaded.is_read(), "{loaded:?}");
    fixture
}

fn acme_sources() -> Vec<catalog::Source> {
    catalog::sources(&[acme()])
}

fn acme() -> crate::config::IndexEntry {
    crate::config::IndexEntry {
        name: "acme".to_string(),
        url: ACME_INDEX.to_string(),
    }
}

fn rel<'a>(tag: &'a str, commit: &str) -> Rel<'a> {
    Rel {
        tag,
        commit: commit.to_string(),
        yanked: None,
        lunar: Some("0.1"),
    }
}

#[test]
fn a_tag_vendor_is_locked_at_its_tag_whatever_its_main_and_working_tree() {
    let case = Case::new("lock");
    let tagged = case.commit(&case.extras);
    // main moves on and the working tree has a change: neither matters.
    case.second_commit();
    write(&case.extras, "dirty.txt", "x\n");
    let results = case.lock().unwrap();
    let row = extras(&results);
    assert_eq!(row.commit, tagged);
    assert_eq!(row.tag.as_deref(), Some("v1"));
    assert_eq!(row.branch, None);
    assert!(row.warnings.is_empty() && !row.dirty, "{row:?}");
    assert_eq!(
        row.plugins
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["extra"]
    );
    // The lunar vendor has no tag: its row and report are as before.
    let lunar = results.iter().find(|r| r.id == "lunar").unwrap();
    assert_eq!(lunar.branch, Some("main"));
    assert_eq!(lunar.tag, None);
    let lock = Lock::load(&case.root).unwrap();
    assert_eq!(lock.vendor("extras").unwrap().tag.as_deref(), Some("v1"));
    assert_eq!(lock.vendor("lunar").unwrap().tag, None);
    let text = case.lock_text().unwrap();
    assert_eq!(text.matches("tag = ").count(), 1, "{text}");
}

#[test]
fn a_tag_that_the_local_clone_lacks_is_an_error_that_names_vendor_update() {
    let case = Case::new("missing");
    case.edit_toml("tag = \"v1\"", "tag = \"v2\"");
    let err = case.lock().unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing", "{err:#}");
    // No index lists the tag: fetch just that tag, then lock.
    assert_eq!(report.next.len(), 2, "{report:?}");
    assert!(
        report.next[0].starts_with("git -C '") && report.next[0].ends_with("' fetch origin tag v2"),
        "{report:?}"
    );
    assert_eq!(report.next[1], "lunar vendor lock");
    assert!(format!("{err:#}").contains("has no tag v2"), "{err:#}");
    assert_eq!(case.lock_text(), None);
    // An index lists v2: update to that release, never to the latest one.
    let fixture = cache(
        "missing",
        EXTRAS_URL,
        &[rel("v2", &"1".repeat(40)), rel("v3", &"2".repeat(40))],
        None,
    );
    let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing", "{err:#}");
    assert_eq!(report.next, ["lunar vendor update extras --tag v2"]);
    assert_eq!(case.lock_text(), None);
}

#[test]
fn the_way_to_a_release_is_one_that_this_lunar_can_take() {
    let case = Case::new("eligible");
    let tagged = case.commit(&case.extras);
    case.edit_toml("tag = \"v1\"", "tag = \"v2\"");
    let yanked = Rel {
        yanked: Some("it breaks the build"),
        ..rel("v2", &"1".repeat(40))
    };
    let newer = Rel {
        lunar: Some("99.0"),
        ..rel("v2", &"1".repeat(40))
    };
    // A yanked release: the update needs --allow-yanked, and says why.
    let fixture = cache("eligible-yanked", EXTRAS_URL, &[yanked], None);
    let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar vendor update extras --tag v2 --allow-yanked"]
    );
    let hint = report.hint.unwrap_or_default();
    assert!(
        hint.contains("index lunar yanks the release: it breaks the build"),
        "{hint}"
    );
    // A release that needs a newer lunar: no update, which would fail.
    let fixture = cache("eligible-newer", EXTRAS_URL, &[newer], None);
    let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.commit_missing", "{err:#}");
    assert_eq!(report.next, ["lunar vendor info lunar/extras"]);
    let hint = report.hint.unwrap_or_default();
    assert!(hint.contains("needs lunar 99.0 or newer"), "{hint}");
    assert!(!hint.contains("vendor update"), "{hint}");
    assert_eq!(case.lock_text(), None);

    // The local tag is not the release: deleting it is offered only when
    // the update that it names can then import the release.
    case.edit_toml("tag = \"v2\"", "tag = \"v1\"");
    let other = "ab".repeat(20);
    let mismatch = |name: &str, release: Rel| {
        let fixture = cache(name, EXTRAS_URL, &[release], None);
        let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "vendor.index_mismatch", "{err:#}");
        assert!(format!("{err:#}").contains(&tagged), "{err:#}");
        report.hint.unwrap_or_default()
    };
    let hint = mismatch(
        "eligible-mismatch-newer",
        Rel {
            lunar: Some("99.0"),
            ..rel("v1", &other)
        },
    );
    assert!(!hint.contains("tag -d"), "{hint}");
    assert!(!hint.contains("vendor update"), "{hint}");
    assert!(hint.contains("needs lunar 99.0 or newer"), "{hint}");
    let hint = mismatch(
        "eligible-mismatch-yanked",
        Rel {
            yanked: Some("it breaks the build"),
            ..rel("v1", &other)
        },
    );
    assert!(
        hint.contains("tag -d v1` and run `lunar vendor update extras --tag v1 --allow-yanked`"),
        "{hint}"
    );
    assert_eq!(case.lock_text(), None);
}

#[test]
fn a_moved_tag_writes_nothing_and_a_new_tag_recovers() {
    let case = Case::new("moved");
    case.lock().unwrap();
    let before = case.lock_text().unwrap();
    let second = case.second_commit();
    git(&case.extras, &["tag", "-f", "v1", &second]);
    // Without an index cache (as offline): no index lists it.
    let err = case.lock().unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.tag_moved", "{err:#}");
    assert_eq!(report.next, ["lunar vendor lock"]);
    assert!(
        report
            .hint
            .as_deref()
            .unwrap()
            .contains("write it as the vendor's tag in lunar.toml"),
        "{report:?}"
    );
    assert_eq!(case.lock_text().unwrap(), before);
    // With a cache whose index lists the vendor: choose its release.
    let fixture = cache("moved", EXTRAS_URL, &[rel("v1", &second)], None);
    let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.tag_moved", "{err:#}");
    assert_eq!(report.next, ["lunar vendor update extras"]);
    assert_eq!(case.lock_text().unwrap(), before);
    // A new tag is not a move: its plugin rows are locked anew.
    git(&case.extras, &["tag", "v2", &second]);
    case.edit_toml("tag = \"v1\"", "tag = \"v2\"");
    let results = case.lock().unwrap();
    assert_eq!(extras(&results).commit, second);
    let lock = Lock::load(&case.root).unwrap();
    let row = lock.vendor("extras").unwrap();
    assert_eq!(
        (row.commit.as_str(), row.tag.as_deref()),
        (second.as_str(), Some("v2"))
    );
    assert_eq!(lock.plugin("more").unwrap().commit, second);
    assert_eq!(lock.plugin("extra").unwrap().commit, second);
}

#[test]
fn the_cached_index_must_pin_the_tag_to_the_local_commit() {
    let case = Case::new("index");
    let tagged = case.commit(&case.extras);
    let other = "ab".repeat(20);
    // Another commit: nothing is written.
    let fixture = cache("index-other", EXTRAS_URL, &[rel("v1", &other)], None);
    let err = with_cache(fixture.cache.path(), || case.lock()).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!("to commit {other}, not {tagged}")),
        "{err:#}"
    );
    assert_eq!(report.next, ["lunar vendor info lunar/extras"]);
    assert_eq!(case.lock_text(), None);
    // Two indexes that disagree: a mismatch too.
    let mut project = case.project();
    project.config.indexes.push(acme());
    let fixture = cache(
        "index-conflict",
        EXTRAS_URL,
        &[rel("v1", &tagged)],
        Some(&[rel("v1", &other)]),
    );
    let err = with_cache(fixture.cache.path(), || {
        vendor::lock_with(&project, &case.home, None, &case.remotes)
    })
    .unwrap_err();
    assert_eq!(error_report(&err).code, "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("and index acme to commit"),
        "{err:#}"
    );
    // Neither commit is the local tag's fault: the hint names both and
    // the maintainers, and deletes nothing.
    let hint = error_report(&err).hint.unwrap_or_default();
    assert!(!hint.contains("tag -d"), "{hint}");
    assert!(
        hint.contains(&tagged) && hint.contains(&other) && hint.contains("maintainers"),
        "{hint}"
    );
    assert_eq!(case.lock_text(), None);
    // A release of another tag only, or another URL: not checked, locked.
    let fixture = cache("index-unlisted", EXTRAS_URL, &[rel("v0", &other)], None);
    with_cache(fixture.cache.path(), || case.lock()).unwrap();
    let fixture = cache(
        "index-other-url",
        "https://github.com/lunar-example/tools",
        &[rel("v1", &other)],
        None,
    );
    with_cache(fixture.cache.path(), || case.lock()).unwrap();
    // The same commit: locked.
    let _ = fs::remove_file(case.root.join("lunar.lock"));
    let fixture = cache("index-same", EXTRAS_URL, &[rel("v1", &tagged)], None);
    let results = with_cache(fixture.cache.path(), || case.lock()).unwrap();
    assert_eq!(extras(&results).commit, tagged);
}

#[test]
fn a_lock_row_of_another_tag_is_a_lock_mismatch_where_the_vendor_is_read() {
    let case = Case::new("read");
    case.lock().unwrap();
    let lock = Lock::load(&case.root).unwrap();
    let project = case.project();
    let entry = project.config.vendor("extras").unwrap();
    vendor::locked_single(&project, &lock, entry).unwrap();
    git(&case.extras, &["tag", "v2"]);
    case.edit_toml("tag = \"v1\"", "tag = \"v2\"");
    let project = case.project();
    let entry = project.config.vendor("extras").unwrap();
    let err = vendor::locked_single(&project, &lock, entry).unwrap_err();
    assert_eq!(error_report(&err).code, "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("locks vendor extras with tag v1 but lunar.toml has tag v2"),
        "{err:#}"
    );
    // And without a tag in lunar.toml.
    case.edit_toml(", tag = \"v2\"", "");
    let project = case.project();
    let entry = project.config.vendor("extras").unwrap();
    let err = vendor::locked_single(&project, &lock, entry).unwrap_err();
    assert!(
        format!("{err:#}").contains("with tag v1 but lunar.toml has no tag"),
        "{err:#}"
    );
}

#[test]
fn build_json_records_the_tag_of_the_locked_vendor_only() {
    let case = Case::new("record");
    git(&case.lunar, &["tag", "v1"]);
    case.edit_toml(
        "local = \"../vendor-repo\",",
        "local = \"../vendor-repo\",\n    tag = \"v1\",",
    );
    case.lock().unwrap();
    let project = case.project();
    let names = ["lunar_info".to_string()];
    let staged = vendor::stage(
        &project,
        &case.home,
        &VendorInput::locked(),
        &VendorIndex::default(),
        &names,
        &case.base.join("staged-locked"),
    )
    .unwrap();
    assert_eq!(staged.records[0].record.tag.as_deref(), Some("v1"));
    let json = serde_json::to_value(&staged.records[0].record).unwrap();
    assert_eq!(json["tag"], "v1");
    let tree = vendor::stage(
        &project,
        &case.home,
        &VendorInput::dir(case.lunar.clone()),
        &VendorIndex::default(),
        &names,
        &case.base.join("staged-tree"),
    )
    .unwrap();
    assert_eq!(tree.records[0].record.tag, None);
    assert!(
        serde_json::to_value(&tree.records[0].record)
            .unwrap()
            .get("tag")
            .is_none()
    );
}

#[test]
fn vendor_show_compares_the_local_tag_and_not_the_local_main() {
    let case = Case::new("show");
    case.lock().unwrap();
    let shown = |case: &Case| {
        vendor::show(&case.project(), &case.home)
            .unwrap()
            .vendors
            .into_iter()
            .find(|v| v.id == "extras")
            .unwrap()
    };
    // main ahead of the tag.
    case.second_commit();
    let ahead = shown(&case);
    assert_eq!(ahead.state, "in sync", "{ahead:?}");
    assert_eq!(ahead.tag.as_deref(), Some("v1"));
    assert_eq!(ahead.local_tag, ahead.locked_commit);
    assert_ne!(ahead.local_main, ahead.locked_commit);
    assert_eq!(ahead.note, None);
    // No local main at all.
    git(&case.extras, &["branch", "-m", "main", "release"]);
    let no_main = shown(&case);
    assert_eq!(no_main.state, "in sync", "{no_main:?}");
    assert_eq!(no_main.local_main, None);
    // The local tag moved.
    git(&case.extras, &["tag", "-f", "v1", "HEAD"]);
    assert_eq!(shown(&case).state, "local tag differs from the lock");
    // A newer release in the cache is a note.
    let tagged = ahead.locked_commit.clone().unwrap();
    let fixture = cache(
        "show",
        EXTRAS_URL,
        &[rel("v1", &tagged), rel("v2", &"cd".repeat(20))],
        None,
    );
    let noted = with_cache(fixture.cache.path(), || shown(&case));
    assert_eq!(
        noted.note.as_deref(),
        Some("lunar/extras offers a newer release, v2: lunar vendor update extras")
    );
    // The tag is gone from the clone: the way to that release, which an
    // index lists or not, never the latest one.
    git(&case.extras, &["tag", "-d", "v1"]);
    let listed = with_cache(fixture.cache.path(), || shown(&case));
    assert_eq!(
        listed.state,
        "the tag is not in the local clone (lunar vendor update extras --tag v1)"
    );
    let unlisted = shown(&case).state;
    assert!(
        unlisted.starts_with("the tag is not in the local clone (git -C '")
            && unlisted.ends_with("' fetch origin tag v1)"),
        "{unlisted}"
    );
    // lunar.toml names another tag than the lock, which the clone has at
    // another commit: the lock is behind lunar.toml, whatever the clone.
    git(&case.extras, &["tag", "v2", "HEAD"]);
    let mut retagged = case.project();
    retagged
        .config
        .vendors
        .iter_mut()
        .find(|v| v.id == "extras")
        .unwrap()
        .tag = Some("v2".to_string());
    let state = vendor::show(&retagged, &case.home)
        .unwrap()
        .vendors
        .into_iter()
        .find(|v| v.id == "extras")
        .unwrap()
        .state;
    assert_eq!(
        state,
        "locked tag differs from lunar.toml (run `lunar vendor lock`)"
    );
}

/// The fixture project with the vendor without features `extras` at tag
/// `v1`, and a lock that locks it at `locked`.
fn index_case(locked: &str) -> (Project, Lock) {
    let mut project = Project::load(&fixture_project()).unwrap();
    project.config.vendors.push(crate::config::VendorEntry {
        id: "extras".to_string(),
        url: EXTRAS_URL.to_string(),
        local: "../extras".to_string(),
        reference: None,
        tag: Some("v1".to_string()),
    });
    let lock = Lock::parse(&format!(
        "version = 4\nvendor = [\n{{ id = \"extras\", url = \"{EXTRAS_URL}\", commit = \"{locked}\", from = \"project\", tag = \"v1\" }},\n]\n"
    ))
    .unwrap();
    (project, lock)
}

fn index_home(name: &str) -> (PathBuf, Home) {
    let dir =
        std::env::temp_dir().join(format!("lunar-index-section-{name}-{}", std::process::id()));
    let _ = remove_tree(&dir);
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    (dir, home)
}

#[test]
fn the_index_section_checks_tagged_vendors_against_the_cache() {
    let (dir, home) = index_home("all");
    let pinned = "12".repeat(20);
    let other = "34".repeat(20);
    let codes = |result: &crate::build::check_all::SectionResult| {
        result
            .problems
            .iter()
            .map(|p| (p.code.clone(), p.level.as_str().to_string()))
            .collect::<Vec<_>>()
    };
    // Without a cache: unavailable, not failed.
    let (project, lock) = index_case(&pinned);
    let result = index_section(&project, &home, &lock);
    assert_eq!(
        (result.name, result.status),
        (Section::Index, Status::Unavailable)
    );
    assert!(
        result
            .reason
            .as_deref()
            .unwrap()
            .contains("the tests read no index cache")
    );
    // Not listed: unavailable.
    let fixture = cache(
        "section-unlisted",
        "https://github.com/lunar-example/tools",
        &[rel("v1", &pinned)],
        None,
    );
    let result = with_cache(fixture.cache.path(), || {
        index_section(&project, &home, &lock)
    });
    assert_eq!(result.status, Status::Unavailable, "{result:?}");
    assert!(
        result
            .reason
            .as_deref()
            .unwrap()
            .contains("no index in the cache lists")
    );
    // No vendor with a tag: nothing to check.
    let plain = Project::load(&fixture_project()).unwrap();
    let result = index_section(&plain, &home, &Lock::default());
    assert_eq!(result.status, Status::Skipped);
    assert_eq!(
        result.reason.as_deref(),
        Some("no vendor of lunar.toml has a tag")
    );
    // The pinned commit: pass.
    let fixture = cache("section-same", EXTRAS_URL, &[rel("v1", &pinned)], None);
    let result = with_cache(fixture.cache.path(), || {
        index_section(&project, &home, &lock)
    });
    assert_eq!(result.status, Status::Pass, "{result:?}");
    assert!(result.problems.is_empty());
    // Another commit: E-VENDOR-INDEX.
    let fixture = cache("section-other", EXTRAS_URL, &[rel("v1", &other)], None);
    let result = with_cache(fixture.cache.path(), || {
        index_section(&project, &home, &lock)
    });
    assert_eq!(
        codes(&result),
        [("E-VENDOR-INDEX".to_string(), "error".to_string())]
    );
    assert_eq!(result.problems[0].vendor.as_deref(), Some("extras"));
    assert!(
        result.problems[0]
            .message
            .contains(&format!("lunar.lock locks tag v1 at {pinned}"))
    );
    // The way out is the release of this tag, not the latest one.
    assert_eq!(
        result.problems[0].next,
        [
            "lunar vendor update extras --tag v1",
            "lunar vendor info lunar/extras"
        ]
    );
    // A lock row of another tag is compared with nothing: the lock check
    // reports it, and the release of lunar.toml's tag is all there is.
    let mut retagged = project.clone();
    retagged.config.vendors.last_mut().unwrap().tag = Some("v2".to_string());
    let fixture = cache(
        "section-retagged",
        EXTRAS_URL,
        &[rel("v1", &pinned), rel("v2", &other)],
        None,
    );
    let result = with_cache(fixture.cache.path(), || {
        index_section(&retagged, &home, &lock)
    });
    assert_eq!(result.status, Status::Pass, "{result:?}");
    assert!(result.problems.is_empty(), "{result:?}");
    // One tag checked and one not: unavailable, naming the one.
    let mut partly = project.clone();
    partly.config.vendors.push(crate::config::VendorEntry {
        id: "more".to_string(),
        url: "https://github.com/lunar-example/more".to_string(),
        local: "../more".to_string(),
        reference: None,
        tag: Some("v1".to_string()),
    });
    let fixture = cache("section-partly", EXTRAS_URL, &[rel("v1", &pinned)], None);
    let result = with_cache(fixture.cache.path(), || {
        index_section(&partly, &home, &lock)
    });
    assert_eq!(result.status, Status::Unavailable, "{result:?}");
    assert!(result.problems.is_empty(), "{result:?}");
    let reason = result.reason.as_deref().unwrap();
    assert!(
        reason.contains("vendor more:") && !reason.contains("vendor extras"),
        "{reason}"
    );
    // Yanked: W-VENDOR-YANKED with the reason.
    let yanked = Rel {
        yanked: Some("broke the build"),
        ..rel("v1", &pinned)
    };
    let fixture = cache("section-yanked", EXTRAS_URL, &[yanked], None);
    let result = with_cache(fixture.cache.path(), || {
        index_section(&project, &home, &lock)
    });
    assert_eq!(
        codes(&result),
        [("W-VENDOR-YANKED".to_string(), "warning".to_string())]
    );
    assert!(
        result.problems[0].message.ends_with(": broke the build"),
        "{result:?}"
    );
    // Two indexes that disagree: E-VENDOR-INDEX.
    let mut both = project.clone();
    both.config.indexes.push(acme());
    let fixture = cache(
        "section-conflict",
        EXTRAS_URL,
        &[rel("v1", &pinned)],
        Some(&[rel("v1", &other)]),
    );
    let result = with_cache(fixture.cache.path(), || index_section(&both, &home, &lock));
    assert_eq!(
        codes(&result),
        [("E-VENDOR-INDEX".to_string(), "error".to_string())]
    );
    assert!(
        result.problems[0]
            .message
            .contains("and index acme to commit"),
        "{result:?}"
    );
    // No update can choose a release that the indexes disagree on.
    assert_eq!(
        result.problems[0].next,
        ["lunar vendor info lunar/extras"],
        "{result:?}"
    );
    let _ = remove_tree(&dir);
}

/// The commit of the lunar vendor, a repository with features, is checked
/// on the main branch of its URL when its row changes, and only then.
#[test]
fn the_commit_of_a_repository_with_features_is_checked_on_its_main_when_its_row_changes() {
    let mut case = Case::new("feature-source");
    let url = case.project().config.lunar_vendor().url.clone();
    let remote = case.base.join("lunar-remote.git");
    git(
        &case.base,
        &[
            "clone",
            "-q",
            "--bare",
            case.lunar.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    case.remotes.stand_in(&url, &remote);
    case.lock().unwrap();
    let locked = case.lock_text();
    // A lock that keeps the row reaches no remote: there is none now.
    case.remotes = crate::index::Remotes::default();
    case.lock().unwrap();
    assert_eq!(case.lock_text(), locked);
    // A commit that only the clone has is refused, and nothing is written.
    case.remotes.stand_in(&url, &remote);
    write(&case.lunar, "lunar_info/more.c", "more\n");
    git(&case.lunar, &["add", "-A"]);
    git(&case.lunar, &["commit", "-q", "-m", "more"]);
    let ahead = case.commit(&case.lunar);
    let err = case.lock().unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(report.at.as_deref(), Some("lunar.lock: vendor lunar"));
    assert!(
        format!("{err:#}").contains(&format!(
            "commit {ahead} of vendor lunar is not on the main branch of github.com/Lunation-Studio/lunarkernel_vendor_oss (or could not be checked)"
        )),
        "{err:#}"
    );
    assert!(
        report.hint.unwrap_or_default().contains("--vendor-dir"),
        "{err:#}"
    );
    assert_eq!(case.lock_text(), locked);
    // Pushed to that main, it is written.
    git(
        &case.lunar,
        &[
            "push",
            "-q",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    case.lock().unwrap();
    let locked = case.lock_text();
    assert!(locked.as_deref().unwrap().contains(&ahead));
    // Another URL at the same commit is checked again, even with
    // features = true for it: it cannot be reached, so it is refused.
    const MOVED: &str = "git@github.com:lunar-example/moved.git";
    case.edit_toml(&url, MOVED);
    let mut trust = crate::config::trust::Trust::load(&case.root).unwrap();
    trust.add_features("github.com/lunar-example/moved");
    trust.save(&case.root).unwrap();
    let err = case.lock().unwrap_err();
    assert_eq!(error_report(&err).code, "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!(
            "commit {ahead} of vendor lunar is not on the main branch of github.com/lunar-example/moved (or could not be checked); a repository with features puts code into the kernel build only at a commit that its trusted URL has (the check: "
        )),
        "{err:#}"
    );
    assert_eq!(case.lock_text(), locked);
    case.remotes.stand_in(MOVED, &remote);
    case.lock().unwrap();
    assert!(case.lock_text().unwrap().contains(MOVED));
}
