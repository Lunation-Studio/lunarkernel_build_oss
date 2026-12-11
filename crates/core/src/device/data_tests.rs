// SPDX-License-Identifier: Apache-2.0
use std::cell::Cell;

use super::*;
use crate::infra::remote::FixtureFetcher;

const URL: &str = "https://devices.invalid/org/data";
const OTHER: &str = "https://devices.invalid/org/more";

fn scratch(name: &str) -> (Home, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp/device-data")
        .join(name);
    let _ = crate::infra::home::remove_tree(&dir);
    fs::create_dir_all(&dir).unwrap();
    let home = Home::new(dir.join("home"));
    home.ensure().unwrap();
    (home, dir)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let tmp = std::env::temp_dir();
    let mut full = vec![
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
    ];
    full.extend_from_slice(args);
    git::run_in(&tmp, dir, &full).unwrap()
}

fn meta(name: &str, flavor: &str, hash: &str) -> String {
    format!(
        "name = \"{name}\"\nflavor = \"{flavor}\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\n\n[partitions.vendor_dlkm]\nmodules = 1\nload_lines = 1\n[partitions.vendor_dlkm.module_sha256]\n\"a.ko\" = \"{hash}\"\n[partitions.vendor_dlkm.list_sha256]\n"
    )
}

fn release(name: &str) -> String {
    format!(
        "file = \"{name}.tar.gz\"\nmodule_set = \"{name}\"\npacked_with = \"lunar 0.1.0\"\nsha256 = \"{}\"\nsize = 10\ntag = \"modules-{name}\"\n",
        "0".repeat(64)
    )
}

const MANIFEST: &str = "schema = 1\nname = \"test data\"\nvisibility = \"private\"\n";

/// A git repository at `dir` with `files`, committed on main; the commit.
fn repo(dir: &Path, files: &[(&str, String)]) -> String {
    let _ = fs::remove_dir_all(dir);
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "data"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn data(url: &str) -> DeviceData {
    DeviceData {
        url: url.to_string(),
        reference: "main".to_string(),
    }
}

fn locked(lock: &mut Lock, url: &str, commit: &str) {
    let mut entries = lock.devices.clone();
    entries.retain(|d| d.url != url);
    entries.push(LockedDevices {
        url: url.to_string(),
        reference: "main".to_string(),
        commit: commit.to_string(),
        from: FROM_PROJECT.to_string(),
    });
    lock.set_devices(entries);
}

/// Creates the bare repository of `url` in `home` with the URL rewritten
/// to the local repository `local`, as git's `insteadOf` does, and
/// fetches the locked commit.
fn fetched(home: &Home, lock: &Lock, url: &str, local: &Path) -> FetchedRepo {
    let normalized = trust::normalize(url).unwrap();
    let bare = home.create_dir_all(cache_relative(&normalized)).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    git(
        &bare,
        &["config", &format!("url.{}.insteadOf", local.display()), url],
    );
    ensure(home, lock, &data(url)).unwrap()
}

fn install_meta(home: &Home, text: &str) {
    let meta = ModuleSetMeta::from_toml(text).unwrap();
    let dir = moduleset::module_set_dir(home, &meta.name).unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(META_FILE), text).unwrap();
}

#[test]
fn slugs_and_github_repositories() {
    assert_eq!(
        cache_relative("github.com/Org/data"),
        Path::new("cache/devices/github.com_Org_data")
    );
    assert_eq!(slug("example.org:2222/a/b"), "example.org_2222_a_b");
    assert_eq!(
        github_repo("github.com/Org/data").as_deref(),
        Some("Org/data")
    );
    assert!(github_repo("github.com/Org").is_none());
    assert!(github_repo("github.com/Org/a/b").is_none());
    assert!(github_repo("gitlab.com/Org/data").is_none());
}

#[test]
fn lock_replaces_the_devices_table() {
    const SHA: &str = "84905449098b147a0fe8a13a9ab0485db25841ed";
    let mut lock = Lock::default();
    locked(&mut lock, "https://devices.invalid/old", SHA);
    let fetcher = FixtureFetcher::new().with_ref(URL, &GitRef::Branch("main".into()), SHA);
    let reports = super::lock(&mut lock, &[data(URL)], &fetcher).unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].previous_commit.is_none());
    assert_eq!(lock.devices.len(), 1);
    let entry = lock
        .devices_entry("https://devices.invalid/org/data.git/")
        .unwrap();
    assert_eq!(
        (entry.commit.as_str(), entry.from.as_str()),
        (SHA, "project")
    );
    // The lock round-trips with the table.
    let text = lock.to_toml().unwrap();
    assert!(
        text.contains(&format!(
            "devices = [\n  {{\n    commit = \"{SHA}\",\n    from = \"project\",\n    ref = \"main\",\n    url = \"{URL}\",\n  }},\n]\n"
        )),
        "{text}"
    );
    assert_eq!(Lock::parse(&text).unwrap(), lock);
    assert_eq!(locked_commit(&lock, &data(URL)).unwrap(), SHA);
    let moved = DeviceData {
        reference: "next".to_string(),
        ..data(URL)
    };
    assert!(
        locked_commit(&lock, &moved)
            .unwrap_err()
            .contains("lunar.lock locks ref main")
    );
}

#[test]
fn a_fetched_repository_is_read_at_its_locked_commit() {
    let (home, dir) = scratch("read");
    let local = dir.join("data");
    let commit = repo(
        &local,
        &[
            (MANIFEST_FILE, MANIFEST.to_string()),
            ("gki/a-1/meta.toml", meta("a-1", "gki", &"1".repeat(64))),
            ("gki/a-1/release.toml", release("a-1")),
            ("ogki/b-1/meta.toml", meta("b-1", "ogki", &"2".repeat(64))),
            ("ogki/b-1/release.toml", release("b-1")),
            ("compare/a-1/x.txt", "ignored\n".to_string()),
            ("README.md", "ignored\n".to_string()),
        ],
    );
    let mut lock = Lock::default();
    let devices = [data(URL)];
    // Not locked, then not fetched.
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    assert!(catalog.unread()[0].contains("is not locked"));
    locked(&mut lock, URL, &commit);
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    assert!(
        catalog.unread()[0].contains("is not fetched"),
        "{:?}",
        catalog.unread()
    );

    let first = fetched(&home, &lock, URL, &local);
    assert!(first.network && first.error.is_none());
    assert!(!ensure(&home, &lock, &data(URL)).unwrap().network);
    // A later commit in the work tree does not change what is read.
    fs::write(local.join("gki/a-1/release.toml"), "broken").unwrap();
    git(&local, &["commit", "-q", "-am", "later"]);
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    assert!(catalog.unread().is_empty());
    let repo = catalog.loaded().next().unwrap();
    assert_eq!(repo.manifest.name, "test data");
    assert_eq!(repo.manifest.visibility, Visibility::Private);
    let names: Vec<(&str, &str)> = repo
        .sets
        .iter()
        .map(|s| (s.flavor.as_str(), s.name.as_str()))
        .collect();
    assert_eq!(names, [("gki", "a-1"), ("ogki", "b-1")]);
    let (_, set) = catalog.find("b-1").unwrap();
    assert_eq!(set.meta_path(), "ogki/b-1/meta.toml");
    assert_eq!(set.release.tag, "modules-b-1");

    let shown = show(&home, &catalog, &lock).unwrap();
    assert!(shown[0].fetched);
    assert_eq!(shown[0].sets[0].state, Installed::Missing);
}

/// The problems of a repository with `files` (devices.toml added unless
/// given).
fn problems(name: &str, files: &[(&str, String)]) -> String {
    let (home, dir) = scratch(name);
    let local = dir.join("data");
    let mut all: Vec<(&str, String)> = files.to_vec();
    if !files.iter().any(|(path, _)| *path == MANIFEST_FILE) {
        all.push((MANIFEST_FILE, MANIFEST.to_string()));
    }
    let commit = repo(&local, &all);
    let mut lock = Lock::default();
    locked(&mut lock, URL, &commit);
    fetched(&home, &lock, URL, &local);
    let err = Catalog::load(&home, &[data(URL)], &lock).unwrap_err();
    let config = err.downcast_ref::<ConfigError>().expect("a ConfigError");
    assert_eq!(config.details.code, Some("devices.invalid"), "{err:#}");
    config.problems.join("\n")
}

#[test]
fn invalid_data_repositories_are_errors() {
    let set = |dir: &str, name: &str, flavor: &str| {
        vec![
            (
                format!("{dir}/meta.toml"),
                meta(name, flavor, &"1".repeat(64)),
            ),
            (format!("{dir}/release.toml"), release(name)),
        ]
    };
    let owned = |files: Vec<(String, String)>| files;
    let check = |name: &str, files: Vec<(String, String)>, expected: &str| {
        let borrowed: Vec<(&str, String)> =
            files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        let text = problems(name, &borrowed);
        assert!(text.contains(expected), "{name}: {text}");
    };
    // The same module set in gki/ and ogki/ of one repository.
    let mut twice = set("gki/a-1", "a-1", "gki");
    twice.extend(set("ogki/a-1", "a-1", "ogki"));
    check("twice", twice, "module set a-1 is in gki/ and ogki/");
    check(
        "name",
        set("gki/a-1", "a-2", "gki"),
        "name \"a-2\" is not the directory name \"a-1\"",
    );
    check(
        "flavor",
        set("gki/a-1", "a-1", "ogki"),
        "flavor \"ogki\" does not match the directory gki/",
    );
    check(
        "release",
        owned(vec![(
            "gki/a-1/meta.toml".to_string(),
            meta("a-1", "gki", "x"),
        )]),
        "gki/a-1/release.toml: missing",
    );
    let mut bad_release = set("gki/a-1", "a-1", "gki");
    bad_release[1].1 = release("a-1")
        .replace("module_set = \"a-1\"", "module_set = \"b\"")
        .replace(&"0".repeat(64), "abc")
        + "url = \"http://example.org/a\"\n";
    let text = problems(
        "bad-release",
        &bad_release
            .iter()
            .map(|(p, t)| (p.as_str(), t.clone()))
            .collect::<Vec<_>>(),
    );
    for expected in [
        "module_set \"b\" is not the directory name",
        "sha256 \"abc\" must be 64",
        "url \"http://example.org/a\" must be an https URL",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    let mut unknown = set("gki/a-1", "a-1", "gki");
    unknown.push((MANIFEST_FILE.to_string(), format!("{MANIFEST}extra = 1\n")));
    check("unknown-key", unknown, "unknown field `extra`");
    let mut schema = set("gki/a-1", "a-1", "gki");
    schema.push((
        MANIFEST_FILE.to_string(),
        MANIFEST.replace("schema = 1", "schema = 2"),
    ));
    check("schema", schema, "schema 2 is not supported");
    let mut skip = set("gki/a-1", "a-1", "gki");
    skip[0].1 = format!(
        "qemu_skip = [{{ module = \"m\", reason = \"r\", reviewed = \"2026-13-01\" }}]\n{}",
        skip[0].1
    );
    check("reviewed", skip, "reviewed: invalid date \"2026-13-01\"");
    // The asset file name is one name, never a path.
    let mut path = set("gki/a-1", "a-1", "gki");
    path[1].1 = release("a-1").replace("file = \"a-1.tar.gz\"", "file = \"../a-1.tar.gz\"");
    check(
        "file",
        path,
        "file \"../a-1.tar.gz\" must be a file name of letters",
    );
    // A partition that `lunar modules import` would reject.
    let mut partition = set("gki/a-1", "a-1", "gki");
    partition[0].1 = partition[0].1.replace("vendor_dlkm", "boot");
    check("partition", partition, "unknown partition \"boot\"");
    // A directory name git would quote is read as it is and rejected.
    check(
        "quoted",
        set("gki/a\tb", "a\\tb", "gki"),
        "\"a\\tb\" is not a module set name",
    );
}

#[test]
fn listed_paths_are_read_as_git_stores_them() {
    let files = |dir: &str| {
        vec![
            (MANIFEST_FILE.to_string(), MANIFEST.to_string()),
            (
                format!("{dir}/a-1/meta.toml"),
                meta("a-1", "gki", &"1".repeat(64)),
            ),
            (format!("{dir}/a-1/release.toml"), release("a-1")),
        ]
    };
    let load = |name: &str, extra: &dyn Fn(&Path)| {
        let (home, dir) = scratch(name);
        let local = dir.join("data");
        let all = files(" gki");
        let borrowed: Vec<(&str, String)> =
            all.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
        repo(&local, &borrowed);
        extra(&local);
        let commit = git(&local, &["rev-parse", "HEAD"]);
        let mut lock = Lock::default();
        locked(&mut lock, URL, &commit);
        fetched(&home, &lock, URL, &local);
        Catalog::load(&home, &[data(URL)], &lock)
    };
    // A leading space keeps a directory out of gki/: nothing is trimmed.
    let catalog = load("spaced", &|_| {}).unwrap();
    assert!(catalog.find("a-1").is_none());
    // A name under gki/ that is not UTF-8 is devices.invalid, not a git
    // error of a lossily decoded name.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let err = load("bytes", &|local| {
            let odd = local
                .join("gki")
                .join(std::ffi::OsStr::from_bytes(b"a\xff"));
            fs::create_dir_all(&odd).unwrap();
            fs::write(odd.join("meta.toml"), meta("a", "gki", &"1".repeat(64))).unwrap();
            fs::write(odd.join("release.toml"), release("a")).unwrap();
            git(local, &["add", "-A"]);
            git(local, &["commit", "-q", "-m", "odd"]);
        })
        .unwrap_err();
        let config = err.downcast_ref::<ConfigError>().expect("a ConfigError");
        assert_eq!(config.details.code, Some("devices.invalid"), "{err:#}");
        let text = config.problems.join("\n");
        assert!(
            text.contains("path \"gki/a\u{fffd}/meta.toml\" is not UTF-8"),
            "{text}"
        );
    }
}

#[test]
fn a_module_set_in_two_repositories_is_an_error() {
    let (home, dir) = scratch("duplicate");
    let mut lock = Lock::default();
    for (url, name) in [(URL, "one"), (OTHER, "two")] {
        let local = dir.join(name);
        let commit = repo(
            &local,
            &[
                (MANIFEST_FILE, MANIFEST.to_string()),
                ("gki/a-1/meta.toml", meta("a-1", "gki", &"1".repeat(64))),
                ("gki/a-1/release.toml", release("a-1")),
            ],
        );
        locked(&mut lock, url, &commit);
        fetched(&home, &lock, url, &local);
    }
    let err = Catalog::load(&home, &[data(URL), data(OTHER)], &lock).unwrap_err();
    let config = err.downcast_ref::<ConfigError>().unwrap();
    assert_eq!(config.details.code, Some("devices.duplicate_set"));
    assert!(
        config.problems[0].contains(
            "module set a-1 is in device data repositories devices.invalid/org/data and devices.invalid/org/more"
        ),
        "{config:?}"
    );
    // One of them alone is fine.
    assert!(Catalog::load(&home, &[data(URL)], &lock).is_ok());
}

#[test]
fn the_stock_status_says_where_the_module_set_comes_from() {
    let (home, dir) = scratch("status");
    let hash = "1".repeat(64);
    let status = |catalog: &Catalog, set: &str| stock_status(&home, catalog, set, "p");
    let reason = |s: StockStatus| s.reason.unwrap_or_default();

    // No device data: a module set installed by hand is local.
    let none = Catalog::default();
    let unchecked = status(&none, "a-1");
    assert_eq!(unchecked.status, StockState::Unchecked);
    assert!(reason(unchecked).starts_with("no device data is configured"));
    install_meta(&home, &meta("a-1", "gki", &hash));
    let local = status(&none, "a-1");
    assert_eq!(local.status, StockState::Local);
    assert_eq!(local.reason.as_deref(), Some(LOCAL_REASON));
    assert!(local.runs());

    let local_repo = dir.join("data");
    let commit = repo(
        &local_repo,
        &[
            (MANIFEST_FILE, MANIFEST.to_string()),
            ("gki/a-1/meta.toml", meta("a-1", "gki", &hash)),
            ("gki/a-1/release.toml", release("a-1")),
        ],
    );
    let devices = [data(URL)];
    let mut lock = Lock::default();
    // Configured, not locked, not fetched: unchecked even when installed.
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    assert!(reason(status(&catalog, "a-1")).contains("is not locked; run `lunar devices lock`"));
    locked(&mut lock, URL, &commit);
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    let not_fetched = status(&catalog, "a-1");
    assert!(!not_fetched.runs());
    assert!(reason(not_fetched).contains("run `lunar devices fetch`"));

    fetched(&home, &lock, URL, &local_repo);
    let catalog = Catalog::load(&home, &devices, &lock).unwrap();
    let checked = status(&catalog, "a-1");
    assert_eq!(
        checked,
        StockStatus {
            status: StockState::Checked,
            set: Some("a-1".to_string()),
            url: Some(URL.to_string()),
            commit: Some(commit.clone()),
            reason: None,
        }
    );
    // qemu_skip and the other fields do not count, the module hashes do.
    install_meta(
        &home,
        &format!(
            "qemu_skip = [{{ module = \"m\", reason = \"r\" }}]\n{}",
            meta("a-1", "gki", &hash).replace("extracted_at = \"x\"", "extracted_at = \"y\"")
        ),
    );
    assert_eq!(status(&catalog, "a-1").status, StockState::Checked);
    install_meta(&home, &meta("a-1", "gki", &"2".repeat(64)));
    let differs = status(&catalog, "a-1");
    assert_eq!(differs.status, StockState::Unchecked);
    assert_eq!(differs.url.as_deref(), Some(URL));
    assert!(reason(differs).contains(
        "is installed but differs from its meta.toml there; run `lunar devices fetch --profile p`"
    ));
    home.remove_tree("modules/a-1").unwrap();
    assert!(
        reason(status(&catalog, "a-1"))
            .contains("a-1 of device data repository devices.invalid/org/data is not installed")
    );
    // Not in a data repository.
    assert!(
        reason(status(&catalog, "b-1"))
            .contains("module set b-1 is in no device data repository and is not installed")
    );
    install_meta(&home, &meta("b-1", "gki", &hash));
    assert_eq!(status(&catalog, "b-1").status, StockState::Local);
    // Checks that ran only partly keep where the module set comes from.
    let partial = checked.clone().partial("lists unknown");
    assert_eq!(partial.status, StockState::Partial);
    assert_eq!(partial.url.as_deref(), Some(URL));
    assert_eq!(partial.reason.as_deref(), Some("lists unknown"));
    assert!(partial.runs());
    let local_partial = status(&catalog, "b-1").partial("lists unknown");
    assert_eq!(
        local_partial.reason.as_deref(),
        Some("local module set, not locked; lists unknown")
    );
    // The build's note says a local module set is not locked, whether its
    // checks ran in full or in part.
    let note = Some("stock module set b-1: local module set, not locked".to_string());
    assert_eq!(status(&catalog, "b-1").local_note(), note);
    assert_eq!(local_partial.local_note(), note);
    assert_eq!(partial.local_note(), None);
    assert_eq!(checked.local_note(), None);
}

/// A module set `name` packed into an archive; its meta.toml and the
/// archive.
fn packed(home: &Home, dir: &Path, name: &str) -> (String, PathBuf) {
    let input = dir.join("in").join(name);
    fs::create_dir_all(input.join("vendor_dlkm")).unwrap();
    fs::write(input.join("vendor_dlkm/a.ko"), b"AAA").unwrap();
    fs::write(input.join("vendor_dlkm/modules.load"), b"a.ko\n").unwrap();
    let inputs = vec![input.display().to_string()];
    moduleset::extract(
        home,
        &moduleset::ExtractRequest {
            inputs: &inputs,
            name,
            device: Some("d"),
            firmware: Some("1"),
            flavor: crate::config::Flavor::Gki,
            system_dlkm_release: None,
            force: false,
            ota: None,
            identity: None,
            absent: &[],
        },
        &mut || bail!("no runner needed"),
    )
    .unwrap();
    let archive = dir.join(format!("{name}.tar.gz"));
    modarchive::pack(home, name, &archive).unwrap();
    let meta = fs::read_to_string(
        moduleset::module_set_dir(home, name)
            .unwrap()
            .join(META_FILE),
    )
    .unwrap();
    home.remove_tree(format!("modules/{name}")).unwrap();
    (meta, archive)
}

struct Copy {
    archive: PathBuf,
    calls: Cell<usize>,
}

impl Downloader for Copy {
    fn download(&self, _: &DataRepo, _: &DataSet, dest: &mut fs::File) -> Result<()> {
        self.calls.set(self.calls.get() + 1);
        std::io::copy(&mut fs::File::open(&self.archive)?, dest)?;
        Ok(())
    }
}

#[test]
fn missing_or_different_module_sets_are_downloaded_checked_and_imported() {
    let (home, dir) = scratch("install");
    let (meta_text, archive) = packed(&home, &dir, "a-1");
    let (sha256, size) = sha256_and_size(&archive).unwrap();
    let set = DataSet {
        name: "a-1".to_string(),
        flavor: "gki".to_string(),
        meta: ModuleSetMeta::from_toml(&meta_text).unwrap(),
        release: Release {
            tag: "modules-a-1".to_string(),
            file: "a-1.tar.gz".to_string(),
            sha256: sha256.clone(),
            size,
            url: None,
            module_set: None,
            packed_with: None,
        },
    };
    let repo = DataRepo {
        url: URL.to_string(),
        normalized: trust::normalize(URL).unwrap(),
        commit: "0".repeat(40),
        manifest: toml::from_str(MANIFEST).unwrap(),
        sets: vec![set.clone()],
    };
    // Failures are recorded next to the bare repository.
    fs::create_dir_all(home.join(cache_relative(&repo.normalized)).unwrap()).unwrap();
    let copy = Copy {
        archive: archive.clone(),
        calls: Cell::new(0),
    };
    assert_eq!(
        install(&home, &repo, &set, &copy).unwrap(),
        SetAction::Installed
    );
    assert_eq!(installed(&home, &set), Installed::Matches);
    assert_eq!(
        install(&home, &repo, &set, &copy).unwrap(),
        SetAction::UpToDate
    );
    assert_eq!(copy.calls.get(), 1);
    // A copy that differs is replaced.
    install_meta(&home, &meta("a-1", "gki", &"9".repeat(64)));
    assert_eq!(
        install(&home, &repo, &set, &copy).unwrap(),
        SetAction::Replaced
    );
    assert_eq!(installed(&home, &set), Installed::Matches);
    // The size and the sha256 of release.toml are checked before import.
    home.remove_tree("modules/a-1").unwrap();
    for (release, expected) in [
        (
            Release {
                size: size + 1,
                ..set.release.clone()
            },
            format!(
                "the archive of a-1 has {size} bytes, release.toml records {}",
                size + 1
            ),
        ),
        (
            Release {
                sha256: "f".repeat(64),
                ..set.release.clone()
            },
            format!(
                "the archive of a-1 has sha256 {sha256}, release.toml records {}",
                "f".repeat(64)
            ),
        ),
    ] {
        let wrong = DataSet {
            release,
            ..set.clone()
        };
        let err = install(&home, &repo, &wrong, &copy).unwrap_err();
        assert_eq!(format!("{err:#}"), expected);
        assert_eq!(installed(&home, &set), Installed::Missing);
        // The build can say why.
        assert_eq!(
            last_failure(&home, &repo, &wrong).as_deref(),
            Some(expected.as_str())
        );
    }
    // An archive whose modules are not those of the data repository's
    // meta.toml is not imported: the installed copy stays as it was.
    let kept = meta("a-1", "gki", &"9".repeat(64));
    install_meta(&home, &kept);
    let other = DataSet {
        meta: ModuleSetMeta::from_toml(&meta("a-1", "gki", &"7".repeat(64))).unwrap(),
        ..set.clone()
    };
    let err = install(&home, &repo, &other, &copy).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "the archive of a-1 does not match gki/a-1/meta.toml of devices.invalid/org/data; nothing installed was changed"
    );
    assert_eq!(
        moduleset::load(&home, "a-1").unwrap().partitions,
        ModuleSetMeta::from_toml(&kept).unwrap().partitions
    );
    // An archive of another module set never replaces that set.
    let (b_meta, b_archive) = packed(&home, &dir, "b-1");
    let (b_sha256, b_size) = sha256_and_size(&b_archive).unwrap();
    let unrelated = meta("b-1", "gki", &"5".repeat(64));
    install_meta(&home, &unrelated);
    let renamed = DataSet {
        release: Release {
            sha256: b_sha256,
            size: b_size,
            ..set.release.clone()
        },
        meta: ModuleSetMeta::from_toml(&b_meta.replace("name = \"b-1\"", "name = \"a-1\""))
            .unwrap(),
        ..set.clone()
    };
    let b_copy = Copy {
        archive: b_archive,
        calls: Cell::new(0),
    };
    let err = install(&home, &repo, &renamed, &b_copy).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "the archive of a-1 holds module set b-1; nothing installed was changed"
    );
    assert_eq!(
        fs::read_to_string(home.join("modules/b-1/meta.toml").unwrap()).unwrap(),
        unrelated
    );
    // Nothing is left behind in the temporary directory.
    assert_eq!(fs::read_dir(home.tmp_dir().unwrap()).unwrap().count(), 0);
    // fetch_sets goes on after a failure.
    let catalog = Catalog {
        repos: vec![(data(URL), RepoState::Loaded(repo.clone()))],
    };
    home.remove_tree("modules/a-1").unwrap();
    let failing = Copy {
        archive: dir.join("none"),
        calls: Cell::new(0),
    };
    let results = fetch_sets(
        &home,
        &catalog,
        &["a-1".to_string(), "z-1".to_string()],
        &failing,
    );
    let actions: Vec<SetAction> = results.iter().map(|r| r.action).collect();
    assert_eq!(actions, [SetAction::Failed, SetAction::Missing]);
    // A later build says the download failed, and why.
    let failed = stock_status(&home, &catalog, "a-1", "p");
    let reason = failed.reason.unwrap_or_default();
    assert!(
        reason.contains("is not installed; its last download failed: ")
            && reason.ends_with("; run `lunar devices fetch --profile p`"),
        "{reason}"
    );
    let results = fetch_sets(&home, &catalog, &["a-1".to_string()], &copy);
    assert_eq!(results[0].action, SetAction::Installed);
    assert_eq!(last_failure(&home, &repo, &set), None);
    // While a repository is not read, a module set in none of the others
    // is unknown, not missing or local.
    let partly = Catalog {
        repos: vec![
            (data(URL), RepoState::Loaded(repo.clone())),
            (
                data(OTHER),
                RepoState::NotFetched {
                    commit: "1".repeat(40),
                },
            ),
        ],
    };
    install_meta(&home, &meta("z-1", "gki", &"3".repeat(64)));
    let results = fetch_sets(&home, &partly, &["z-1".to_string()], &copy);
    assert_eq!(results[0].action, SetAction::Unread);
    assert!(
        results[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("devices.invalid/org/more is not fetched"),
        "{results:?}"
    );
}

#[test]
fn download_failures_are_kept_per_commit_and_never_through_links() {
    let (home, dir) = scratch("failures");
    let set = DataSet {
        name: "a-1".to_string(),
        flavor: "gki".to_string(),
        meta: ModuleSetMeta::from_toml(&meta("a-1", "gki", &"1".repeat(64))).unwrap(),
        release: toml::from_str(&release("a-1")).unwrap(),
    };
    let at = |commit: char| DataRepo {
        url: URL.to_string(),
        normalized: trust::normalize(URL).unwrap(),
        commit: commit.to_string().repeat(40),
        manifest: toml::from_str(MANIFEST).unwrap(),
        sets: vec![set.clone()],
    };
    let (a, b) = (at('a'), at('b'));
    let bare = home.join(cache_relative(&a.normalized)).unwrap();
    fs::create_dir_all(&bare).unwrap();
    record_failure(&home, &a, &set, Some("failed at a"));
    // A failure or a success at another commit leaves it as it is.
    record_failure(&home, &b, &set, Some("failed at b"));
    assert_eq!(
        last_failure(&home, &a, &set).as_deref(),
        Some("failed at a")
    );
    assert_eq!(
        last_failure(&home, &b, &set).as_deref(),
        Some("failed at b")
    );
    record_failure(&home, &b, &set, None);
    assert_eq!(last_failure(&home, &b, &set), None);
    assert_eq!(
        last_failure(&home, &a, &set).as_deref(),
        Some("failed at a")
    );
    // Another archive at the same commit is not the one that failed.
    let other = DataSet {
        release: Release {
            sha256: "f".repeat(64),
            ..set.release.clone()
        },
        ..set.clone()
    };
    assert_eq!(last_failure(&home, &a, &other), None);
    // A link at the record is replaced, never written through, and a
    // linked record is not read.
    #[cfg(unix)]
    {
        let target = dir.join("target");
        let planted = format!(
            "commit = \"{}\"\nsha256 = \"{}\"\nreason = \"planted\"\n",
            b.commit, set.release.sha256
        );
        fs::write(&target, &planted).unwrap();
        let record = failure_path(&home, &b, &set).unwrap();
        std::os::unix::fs::symlink(&target, &record).unwrap();
        assert_eq!(last_failure(&home, &b, &set), None);
        record_failure(&home, &b, &set, Some("failed at b"));
        assert_eq!(fs::read_to_string(&target).unwrap(), planted);
        assert!(!fs::symlink_metadata(&record).unwrap().is_symlink());
        // Nor is a record in a linked directory read, written or removed.
        let elsewhere = dir.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let planted = planted.replace(&b.commit, &a.commit);
        fs::write(elsewhere.join("a-1.toml"), &planted).unwrap();
        let commit_dir = bare.join(FAILED_DIR).join(&a.commit);
        fs::remove_dir_all(&commit_dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &commit_dir).unwrap();
        assert_eq!(last_failure(&home, &a, &set), None);
        record_failure(&home, &a, &set, Some("failed at a"));
        record_failure(&home, &a, &set, None);
        assert_eq!(
            fs::read_to_string(elsewhere.join("a-1.toml")).unwrap(),
            planted
        );
    }
}

#[test]
fn downloads_stop_at_the_recorded_size_and_stay_on_https() {
    let (home, _) = scratch("capped");
    let mut out = Vec::new();
    assert_eq!(
        copy_capped(&mut &b"0123456789"[..], &mut out, 10).unwrap(),
        10
    );
    let mut out = Vec::new();
    let err = copy_capped(&mut &b"0123456789A"[..], &mut out, 10).unwrap_err();
    assert_eq!(
        err.to_string(),
        "the download is larger than the 10 bytes release.toml records; stopped"
    );
    // Not one byte more than the size plus the one that tells.
    assert_eq!(out.len(), 11);
    let path = home.tmp_dir().unwrap().join("x");
    let mut file = fs::File::create(&path).unwrap();
    let err = https_get(
        "http://127.0.0.1:9/a.tar.gz?X-Signature=secret#part",
        10,
        &mut file,
    )
    .unwrap_err();
    let err = format!("{err:#}");
    // A signed link's query and fragment never reach the error.
    assert!(
        err.contains("https only") && err.contains("http://127.0.0.1:9/a.tar.gz"),
        "{err}"
    );
    assert!(!err.contains("secret") && !err.contains("part"), "{err}");
    assert_eq!(
        without_url_queries(
            "cannot reach https://h.invalid/a?sig=1&x=2 (to \"http://h.invalid/b#f\") and h.invalid/c?d"
        ),
        "cannot reach https://h.invalid/a (to \"http://h.invalid/b\") and h.invalid/c?d"
    );
}

#[test]
fn qemu_skip_of_a_data_repository_module_set() {
    let mut set_meta = ModuleSetMeta::from_toml(&format!(
        "qemu_skip = [{{ module = \"gunyah_qcom\", reason = \"SMC\", reviewed = \"2026-11-21\" }}]\n{}",
        meta("a-1", "gki", &"1".repeat(64))
    ))
    .unwrap();
    let repo = DataRepo {
        url: URL.to_string(),
        normalized: trust::normalize(URL).unwrap(),
        commit: "0".repeat(40),
        manifest: toml::from_str(MANIFEST).unwrap(),
        sets: vec![DataSet {
            name: "a-1".to_string(),
            flavor: "gki".to_string(),
            meta: set_meta.clone(),
            release: toml::from_str(&release("a-1")).unwrap(),
        }],
    };
    let catalog = Catalog {
        repos: vec![(data(URL), RepoState::Loaded(repo))],
    };
    let (repo, entry, skips) = data_qemu_skip(&catalog, "a-1").unwrap();
    assert_eq!(repo.normalized, "devices.invalid/org/data");
    assert_eq!(entry.meta_path(), "gki/a-1/meta.toml");
    assert_eq!(skips[0].reviewed.as_deref(), Some("2026-11-21"));
    assert!(data_qemu_skip(&catalog, "b-1").is_none());
    // The data repository's entries replace the installed copy's: an entry
    // only the installed copy has is gone.
    let mut local = ModuleSetMeta::from_toml(&format!(
        "qemu_skip = [{{ module = \"local_only\", reason = \"r\" }}]\n{}",
        meta("a-1", "gki", &"1".repeat(64))
    ))
    .unwrap();
    assert!(apply_qemu_skip(&catalog, "a-1", &mut local).is_some());
    let modules: Vec<&str> = local.qemu_skip.iter().map(|s| s.module.as_str()).collect();
    assert_eq!(modules, ["gunyah_qcom"]);
    let mut elsewhere = ModuleSetMeta::from_toml(&format!(
        "qemu_skip = [{{ module = \"local_only\", reason = \"r\" }}]\n{}",
        meta("b-1", "gki", &"1".repeat(64))
    ))
    .unwrap();
    assert!(apply_qemu_skip(&catalog, "b-1", &mut elsewhere).is_none());
    assert_eq!(elsewhere.qemu_skip[0].module, "local_only");
    // verify qemu runs the modules of the set it is given, under the skip
    // policy of that set.
    let (home, _) = scratch("qemu-set");
    let installed = |dir: &str, text: &str| {
        let dir = home.join(format!("modules/{dir}")).unwrap();
        fs::create_dir_all(dir.join("vendor_dlkm")).unwrap();
        fs::write(dir.join(META_FILE), text).unwrap();
    };
    let local_skip = |name: &str| {
        format!(
            "qemu_skip = [{{ module = \"local_only\", reason = \"r\" }}]\n{}",
            meta(name, "gki", &"1".repeat(64))
        )
    };
    installed("a-1", &local_skip("a-1"));
    let (set, source) = qemu_set(&home, &catalog, "a-1").unwrap();
    assert!(source.is_some());
    let modules: Vec<&str> = set
        .meta
        .qemu_skip
        .iter()
        .map(|s| s.module.as_str())
        .collect();
    assert_eq!(modules, ["gunyah_qcom"]);
    installed("b-1", &local_skip("b-1"));
    let (set, source) = qemu_set(&home, &catalog, "b-1").unwrap();
    assert!(source.is_none());
    assert_eq!(set.meta.qemu_skip[0].module, "local_only");
    // A copy whose meta.toml names another set never takes that set's
    // policy, or its own: it is refused.
    installed("c-1", &local_skip("a-1"));
    let err = qemu_set(&home, &catalog, "c-1").unwrap_err();
    let config = err.downcast_ref::<ConfigError>().expect("a ConfigError");
    assert_eq!(
        config.details.code,
        Some("moduleset.name_mismatch"),
        "{err:#}"
    );
    assert_eq!(
        crate::infra::error::error_report(&err).at.as_deref(),
        Some("modules/c-1/meta.toml")
    );
    set_meta.qemu_skip[0].reviewed = Some("21.11.2026".to_string());
    let err = set_meta.check_qemu_skip().unwrap_err().to_string();
    assert!(err.contains("reviewed: invalid date"), "{err}");
}
