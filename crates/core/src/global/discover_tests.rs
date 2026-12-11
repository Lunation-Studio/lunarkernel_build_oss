// SPDX-License-Identifier: Apache-2.0
//! Global plugins end to end: vendor repositories, their bare
//! repositories in a data directory and global.toml, all of the test's
//! own; the data directory, the cache base and LUNAR_HOME are passed in,
//! so that no test reads or writes those of the user who runs them.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

use super::*;
use crate::config::Project;
use crate::config::lock::Lock;
use crate::config::trust::Trust;
use crate::index::tests::{git, write};
use crate::infra::error::error_report;
use crate::plugin::api::Command;
use crate::plugin::command::{self, PluginsSource, ProjectSide, Request};

const ACME: &str = "https://github.com/acme/lunar-tools";
const OTHER: &str = "https://github.com/other/lunar-tools";

/// The entry of a command plugin: a result with `said` as its text.
fn run_sh(said: &str) -> String {
    format!(
        "#!/bin/sh\nprintf '{{\"schema_version\":2,\"exit\":0,\"document\":{{}},\"text\":\"{said}\"}}' >\"$LUNAR_PLUGIN_OUT/result.json\"\n"
    )
}

/// A command plugin `name` with `commands`, `reads` and `extra` lines.
fn command_plugin(name: &str, commands: &[&str], reads: &[&str], extra: &str) -> String {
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

/// The plugin.toml of a Rust command plugin `name`.
fn rust_plugin(name: &str) -> String {
    format!(
        "schema = 1\nname = \"{name}\"\nversion = \"1\"\ncommands = [\"{name}\"]\n\n[entry]\ncargo = \"{name}\"\n"
    )
}

/// The Cargo files of the Rust plugin `name` below `p/<name>/`.
fn rust_files(name: &str) -> Vec<(String, String)> {
    vec![
        (
            format!("p/{name}/Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
            ),
        ),
        (
            format!("p/{name}/Cargo.lock"),
            format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        ),
        (
            format!("p/{name}/src/main.rs"),
            "fn main() {\n    let out = std::env::var(\"LUNAR_PLUGIN_OUT\").unwrap();\n    let result = r#\"{\"schema_version\":2,\"exit\":0,\"document\":{},\"text\":\"built\"}\"#;\n    std::fs::write(format!(\"{out}/result.json\"), result).unwrap();\n}\n".to_string(),
        ),
    ]
}

/// The files of the vendor `id` with the plugins `(name, plugin.toml)`
/// below `p/`, each with an executable run.sh.
fn files(id: &str, plugins: &[(&str, String)]) -> Vec<(String, String)> {
    let listed: Vec<String> = plugins.iter().map(|(p, _)| format!("\"p/{p}\"")).collect();
    let mut files = vec![(
        "vendor.toml".to_string(),
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nvisibility = \"public\"\nplugins = [{}]\n\n[license]\nspdx = \"Apache-2.0\"\n",
            listed.join(", ")
        ),
    )];
    for (name, text) in plugins {
        files.push((format!("p/{name}/plugin.toml"), text.clone()));
        files.push((format!("p/{name}/run.sh"), run_sh(name)));
    }
    files
}

fn code(err: &anyhow::Error) -> &'static str {
    error_report(err).code
}

/// Vendor repositories, a data directory, a cache base and LUNAR_HOME of
/// the test's own.
struct World {
    base: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    home: Home,
}

impl World {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "lunar-global-discover-{name}-{}",
            std::process::id()
        ));
        let _ = remove_tree(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        Self {
            data: base.join("data/lunar"),
            cache: base.join("cache/lunar"),
            home: Home::new(base.join("home")),
            base,
        }
    }

    fn work(&self, url: &str) -> PathBuf {
        let name = url.trim_start_matches("https://").replace(['/', '.'], "-");
        self.base.join("work").join(name)
    }

    /// Commits `files` to the repository of `url` and tags the commit
    /// `tag`; the commit.
    fn commit(&self, url: &str, files: &[(String, String)], tag: &str) -> String {
        let work = self.work(url);
        if !work.join(".git").exists() {
            fs::create_dir_all(&work).unwrap();
            git(&work, &["init", "-q", "-b", "main"]);
        }
        for (path, text) in files {
            write(&work, path, text);
            if path.ends_with(".sh") {
                fs::set_permissions(work.join(path), fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", tag]);
        git(&work, &["tag", "-f", tag]);
        git(&work, &["rev-parse", "HEAD"])
    }

    fn repository(&self, url: &str) -> PathBuf {
        self.data
            .join(super::super::VENDORS_DIR)
            .join(super::super::repository_name(url).unwrap())
    }

    /// Imports `refs/tags/<tag>` of the repository of `url` into its bare
    /// repository, made when missing.
    fn import(&self, url: &str, tag: &str) {
        let bare = self.repository(url);
        if !bare.exists() {
            fs::create_dir_all(&bare).unwrap();
            git(&bare, &["init", "-q", "--bare", "--template="]);
        }
        let work = self.work(url);
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().unwrap(),
                &format!("+refs/tags/{tag}:refs/tags/{tag}"),
            ],
        );
    }

    /// The row that `text`, the plugin.toml of `name` of the vendor `id`
    /// at `commit`, gives.
    fn row(id: &str, name: &str, text: &str, commit: &str) -> GlobalPlugin {
        let manifest = crate::plugin::discover::check_named(Path::new(name), name, text).unwrap();
        approval_row(&manifest, id, &format!("p/{name}"), commit)
    }

    /// Writes global.toml with `vendors` and `plugins`.
    fn install(&self, vendors: &[(&str, &str, &str, &str)], plugins: Vec<GlobalPlugin>) {
        let document = Document {
            schema: 1,
            vendor: vendors
                .iter()
                .map(|(id, url, tag, commit)| GlobalVendor {
                    id: id.to_string(),
                    url: url.to_string(),
                    tag: tag.to_string(),
                    commit: commit.to_string(),
                })
                .collect(),
            plugin: plugins,
        };
        Store::exclusive_in(self.data.clone(), None)
            .unwrap()
            .save(&document)
            .unwrap();
    }

    /// A global vendor `id` at `url` whose command plugins are all
    /// approved as its release `v1` declares them; its commit.
    fn vendor(&self, id: &str, url: &str, plugins: &[(&str, String)]) -> String {
        self.vendor_with(id, url, plugins, &[])
    }

    /// [`World::vendor`] with `more` files.
    fn vendor_with(
        &self,
        id: &str,
        url: &str,
        plugins: &[(&str, String)],
        more: &[(String, String)],
    ) -> String {
        let mut all = files(id, plugins);
        all.extend(more.iter().cloned());
        let commit = self.commit(url, &all, "v1");
        self.import(url, "v1");
        let rows = plugins
            .iter()
            .filter_map(|(name, text)| {
                let row = Self::row(id, name, text, &commit);
                let manifest =
                    crate::plugin::discover::check_named(Path::new(name), name, text).unwrap();
                usable(&manifest).is_none().then_some(row)
            })
            .collect();
        self.install(&[(id, url, "v1", &commit)], rows);
        commit
    }

    fn discover(&self, project: Option<&Path>) -> Result<GlobalPlugins> {
        discover_in(&self.data, Some(self.cache.clone()), project, &self.home)
    }

    /// A project of the test's own: the fixture project at
    /// `<base>/project`.
    fn project(&self) -> Project {
        let mut project = Project::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
        )
        .unwrap();
        project.root = self.base.join("project");
        fs::create_dir_all(&project.root).unwrap();
        project
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = remove_tree(&self.base);
    }
}

fn bwrap(test: &str) -> Option<Bwrap> {
    crate::plugin::hook::testing::bwrap(test)
}

/// Runs the command `word` of `plugin` outside a project, or inside the
/// project `inside`.
fn run(
    world: &World,
    plugin: &Plugin,
    word: &str,
    bwrap: Bwrap,
    inside: Option<&Project>,
) -> Result<crate::plugin::api::CommandResult> {
    run_out(world, plugin, word, bwrap, inside, None)
}

/// [`run`] with the output directory `out` (`--out`).
fn run_out(
    world: &World,
    plugin: &Plugin,
    word: &str,
    bwrap: Bwrap,
    inside: Option<&Project>,
    out: Option<&str>,
) -> Result<crate::plugin::api::CommandResult> {
    run_with(&world.home, plugin, word, bwrap, inside, out)
}

/// [`run_out`] with LUNAR_HOME `home`.
fn run_with(
    home: &Home,
    plugin: &Plugin,
    word: &str,
    bwrap: Bwrap,
    inside: Option<&Project>,
    out: Option<&str>,
) -> Result<crate::plugin::api::CommandResult> {
    let lock = Lock::default();
    let trust = Trust::default();
    command::run(Request {
        plugin,
        home,
        lunar_exe: Path::new("lunar"),
        command: Command {
            name: word.to_string(),
            ..Command::default()
        },
        out,
        requires: Vec::new(),
        bwrap: Some(bwrap),
        project: inside.map(|project| ProjectSide {
            project,
            lock: &lock,
            trust: &trust,
            vendor: crate::build::vendor::VendorInput::locked(),
            vendor_id: crate::config::LUNAR_VENDOR.to_string(),
            lunar_dir: None,
            plugins: PluginsSource::Unavailable("no vendor without features"),
        }),
    })
}

#[test]
fn an_installed_global_command_runs_outside_a_project() {
    let Some(bwrap) = bwrap("an_installed_global_command_runs_outside_a_project") else {
        return;
    };
    let world = World::new("outside");
    world.vendor(
        "acme-tools",
        ACME,
        &[("hello", command_plugin("hello", &["hello"], &[], ""))],
    );
    let mut found = world.discover(None).unwrap();
    found.outside_project();
    assert!(found.unavailable.is_empty(), "{:?}", found.unavailable);
    let plugin = found.provider("hello").unwrap().unwrap();
    assert_eq!(plugin.origin.label(), "global:acme-tools");
    assert!(plugin.extracted.is_some());
    let result = run(&world, plugin, "hello", bwrap, None).unwrap();
    assert_eq!(result.exit, 0);
    assert_eq!(result.text.as_deref(), Some("hello"));
    assert!(found.provider("other").unwrap().is_none());
}

#[test]
fn a_cache_inside_the_project_is_refused_with_its_binary() {
    let world = World::new("cache-inside");
    world.vendor_with(
        "acme-tools",
        ACME,
        &[("kbuilt", rust_plugin("kbuilt"))],
        &rust_files("kbuilt"),
    );
    let project = world.project();
    // XDG_CACHE_HOME in the project, with a binary where a build would be.
    let cache = project.root.join(".cache/lunar");
    let planted = cache.join("plugin-cache/global/key/_cargo/bin/x/kbuilt");
    write(&planted, "kbuilt", "#!/bin/sh\n");
    let err = discover_in(&world.data, Some(cache), Some(&project.root), &world.home)
        .expect_err("a cache inside the project");
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    assert!(format!("{err:#}").contains("inside the project"), "{err:#}");
    // Outside the project the cache is used.
    world.discover(Some(&project.root)).unwrap();
}

/// The cached binary of a global plugin and its fetch stamp are opened
/// from the cache level by level: a link on the way, or a file of another
/// user, is refused, never run.
#[test]
fn a_cached_binary_reached_through_a_link_or_of_another_user_is_refused() {
    let Some(bwrap) = bwrap("a_cached_binary_reached_through_a_link_is_refused") else {
        return;
    };
    let world = World::new("cache-link");
    world.vendor_with(
        "acme-tools",
        ACME,
        &[("kbuilt", rust_plugin("kbuilt"))],
        &rust_files("kbuilt"),
    );
    let found = world.discover(None).unwrap();
    let plugin = found.provider("kbuilt").unwrap().unwrap();
    let paths = cargo::plugin_paths(&world.home, plugin).unwrap();
    assert!(paths.private);
    // bin/ is a link to a directory of planted binaries.
    let relative = paths.binary.strip_prefix(paths.base.join("bin")).unwrap();
    let evil = world.base.join("evil");
    write(
        &evil.join(relative.parent().unwrap()),
        "kbuilt",
        "#!/bin/sh\n",
    );
    fs::set_permissions(evil.join(relative), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(&paths.base).unwrap();
    symlink(&evil, paths.base.join("bin")).unwrap();
    let err = cargo::build(&world.home, plugin, cargo::BuildIsolation::Sandbox(&bwrap))
        .expect_err("a binary through a link");
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    assert!(cargo::built(&world.home, plugin).is_none());
    // A binary that another user owns.
    fs::remove_file(paths.base.join("bin")).unwrap();
    write(paths.binary.parent().unwrap(), "kbuilt", "#!/bin/sh\n");
    fs::set_permissions(&paths.binary, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::chown(&paths.binary, Some(4242), Some(4242)).unwrap();
    let err = cargo::build(&world.home, plugin, cargo::BuildIsolation::Sandbox(&bwrap))
        .expect_err("a binary of another user");
    assert_eq!(code(&err), "config.invalid", "{err:#}");
}

/// A host Rust plugin in the same repository runs nowhere as a global
/// plugin: the command plugin's dependencies are fetched in the network
/// sandbox all the same.
#[test]
fn a_host_rust_plugin_beside_does_not_take_the_fetch_to_the_host() {
    let Some(bwrap) = bwrap("a_host_rust_plugin_beside_does_not_take_the_fetch_to_the_host") else {
        return;
    };
    let world = World::new("host-beside");
    let host = "schema = 1\nname = \"hostly\"\nversion = \"1\"\npermission = \"host\"\n\n[entry]\ncargo = \"hostly\"\n";
    let mut more = rust_files("kbuilt");
    more.extend(rust_files("hostly"));
    world.vendor_with(
        "acme-tools",
        ACME,
        &[
            ("hostly", host.to_string()),
            ("kbuilt", rust_plugin("kbuilt")),
        ],
        &more,
    );
    let found = world.discover(None).unwrap();
    assert!(
        found.unavailable.iter().any(|u| u.name == "hostly"),
        "{:?}",
        found.unavailable
    );
    let seen = Seen::default();
    let fetched = fetch_with(&found, &world.home, || Ok(bwrap.clone()), seen.fetch());
    assert_eq!(fetched.len(), 1, "{fetched:?}");
    assert_eq!(fetched[0].name, "kbuilt");
    assert!(fetched[0].error.is_none(), "{:?}", fetched[0].error);
    assert_eq!(seen.take(), ["kbuilt in the sandbox"]);
    assert_eq!(fetched[0].cargo, Some(Permission::Network));
    // Without a network sandbox nothing is fetched, on the host neither.
    let refused = fetch_with(
        &found,
        &world.home,
        || Err(sandbox::Unavailable::settled("no bwrap here".to_string())),
        seen.fetch(),
    );
    assert!(seen.take().is_empty());
    assert_eq!(refused[0].cargo, None);
    assert_eq!(
        refused[0].error.as_ref().map(|e| e.code),
        Some("plugin.sandbox_unavailable")
    );
}

/// The fetches that [`fetch_with`] starts, each with the isolation it
/// was given; each is the real fetch.
#[derive(Default)]
struct Seen(std::cell::RefCell<Vec<String>>);

impl Seen {
    fn fetch(&self) -> impl Fn(&Home, &Plugin, &cargo::FetchIsolation) -> Result<()> + '_ {
        |home, plugin, isolation| {
            let how = match isolation {
                cargo::FetchIsolation::Sandbox(_) => "in the sandbox",
                cargo::FetchIsolation::Host => "on the host",
            };
            self.0.borrow_mut().push(format!("{} {how}", plugin.name));
            cargo::fetch_vendor(home, plugin, isolation)
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut())
    }
}

/// A Git repository of the Cargo package `dep` at `dir`; its URL.
fn dependency(dir: &Path) -> String {
    write(
        dir,
        "Cargo.toml",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        dir,
        "src/lib.rs",
        "pub fn said() -> &'static str {\n    \"built\"\n}\n",
    );
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "dep"]);
    format!("file://{}", dir.display())
}

/// The files of the Rust plugin `name` ([`rust_files`]) that says what
/// the Git dependency at `url` gives, with Cargo.lock as cargo writes it
/// (with the Cargo home `cargo_home`).
fn rust_files_with(name: &str, url: &str, cargo_home: &Path) -> Vec<(String, String)> {
    let package =
        std::env::temp_dir().join(format!("lunar-dep-lock-{name}-{}", std::process::id()));
    let _ = remove_tree(&package);
    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = {{ git = \"{url}\" }}\n\n[workspace]\n"
    );
    let main = "fn main() {\n    let out = std::env::var(\"LUNAR_PLUGIN_OUT\").unwrap();\n    let result = format!(r#\"{{\"schema_version\":2,\"exit\":0,\"document\":{{}},\"text\":\"{}\"}}\"#, dep::said());\n    std::fs::write(format!(\"{out}/result.json\"), result).unwrap();\n}\n";
    write(&package, "Cargo.toml", &manifest);
    write(&package, "src/main.rs", main);
    let toolchain = cargo::toolchain("the test").unwrap();
    let output = std::process::Command::new(&toolchain.cargo)
        .args(["generate-lockfile", "--manifest-path"])
        .arg(package.join("Cargo.toml"))
        .env("CARGO_HOME", cargo_home)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let lock = fs::read_to_string(package.join("Cargo.lock")).unwrap();
    remove_tree(&package).unwrap();
    vec![
        (format!("p/{name}/Cargo.toml"), manifest),
        (format!("p/{name}/Cargo.lock"), lock),
        (format!("p/{name}/src/main.rs"), main.to_string()),
    ]
}

/// What `lunar plugin fetch --global` fetches outside a project, with a
/// LUNAR_HOME of its own, builds offline in a project with another one:
/// the Cargo home of a global plugin is in the cache of the global
/// plugins, and the fetch runs in the network sandbox.
#[test]
fn fetched_outside_a_project_builds_offline_inside_one() {
    let Some(bwrap) = bwrap("fetched_outside_a_project_builds_offline_inside_one") else {
        return;
    };
    let world = World::new("fetch-outside");
    // The dependency sits in the plugin's Cargo home in the cache: the
    // one place besides the plugin and the toolchain that the network
    // sandbox shows. Only the fetch copies it to where the build reads.
    let cache = super::super::plugin_cache_in(Some(world.cache.clone()), None).unwrap();
    let cargo_home = cargo::global_paths(&cache, ACME, "", "", "", "").home;
    let url = dependency(&cargo_home.join("deps/dep"));
    world.vendor_with(
        "acme-tools",
        ACME,
        &[("kbuilt", rust_plugin("kbuilt"))],
        &rust_files_with("kbuilt", &url, &world.base.join("host-cargo")),
    );
    let outside = world.discover(None).unwrap();
    let seen = Seen::default();
    let fetched = fetch_with(&outside, &world.home, || Ok(bwrap.clone()), seen.fetch());
    assert!(fetched[0].error.is_none(), "{:?}", fetched[0].error);
    assert_eq!(seen.take(), ["kbuilt in the sandbox"]);
    assert_eq!(fetched[0].cargo, Some(Permission::Network));
    drop(outside);
    let project = world.project();
    let home = Home::new(project.root.join(".lunar"));
    let inside = discover_in(
        &world.data,
        Some(world.cache.clone()),
        Some(&project.root),
        &home,
    )
    .unwrap();
    let plugin = inside.provider("kbuilt").unwrap().unwrap();
    let result = run_with(&home, plugin, "kbuilt", bwrap.clone(), Some(&project), None).unwrap();
    assert_eq!(result.text.as_deref(), Some("built"));
    // The next run takes the built binary.
    let binary = cargo::built(&home, plugin).unwrap();
    assert!(binary.starts_with(&cache), "{}", binary.display());
    let result = run_with(&home, plugin, "kbuilt", bwrap, Some(&project), None).unwrap();
    assert_eq!(result.exit, 0);
}

/// Inside a project whose LUNAR_HOME its group may write, global plugins
/// are extracted into a directory of the cache of the global plugins that
/// is lunar's user's alone, and their key and build read that copy.
#[test]
fn global_plugins_are_extracted_into_a_private_directory_of_the_cache() {
    let world = World::new("private-scratch");
    world.vendor_with(
        "acme-tools",
        ACME,
        &[("kbuilt", rust_plugin("kbuilt"))],
        &rust_files("kbuilt"),
    );
    let project = world.project();
    let lunar = project.root.join(".lunar");
    fs::create_dir_all(&lunar).unwrap();
    fs::set_permissions(&lunar, fs::Permissions::from_mode(0o775)).unwrap();
    let home = Home::new(lunar.clone());
    let cache = world.cache.join("plugin-cache/global");
    for project in [Some(project.root.as_path()), None] {
        let found = discover_in(&world.data, Some(world.cache.clone()), project, &home).unwrap();
        let plugin = found.provider("kbuilt").unwrap().unwrap();
        let scratch = found.scratch.as_ref().unwrap().0.clone();
        assert_eq!(scratch.parent(), Some(cache.join("tmp").as_path()));
        for dir in [&scratch, &cache.join("tmp")] {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
        let extracted = plugin.extracted.clone().unwrap();
        assert!(extracted.starts_with(&scratch), "{}", extracted.display());
        let (root, _, _) = cargo::package_of(&home, plugin).unwrap().unwrap();
        assert!(root.starts_with(&scratch), "{}", root.display());
        drop(found);
        assert!(!scratch.exists());
    }
    // Nothing was extracted below LUNAR_HOME.
    let tmp = lunar.join("tmp");
    assert!(!tmp.exists() || fs::read_dir(&tmp).unwrap().next().is_none());
}

#[test]
fn the_project_shadows_a_global_vendor_by_id_or_url_and_a_plugin_by_name() {
    let world = World::new("shadow");
    world.vendor(
        "acme-tools",
        ACME,
        &[
            ("hello", command_plugin("hello", &["hello"], &[], "")),
            ("greet", command_plugin("greet", &["greet"], &[], "")),
        ],
    );
    let entry = |id: &str, url: &str| crate::config::VendorEntry {
        id: id.to_string(),
        url: url.to_string(),
        local: format!("vendor/{id}"),
        reference: None,
        tag: None,
    };
    // The same ID, and the same URL written another way: the whole vendor.
    for project in [
        entry("acme-tools", OTHER),
        entry("tools", "git@github.com:acme/lunar-tools.git"),
    ] {
        let mut found = world.discover(None).unwrap();
        found.shadow(std::slice::from_ref(&project), &BTreeMap::new());
        assert!(found.plugins.is_empty());
        assert_eq!(found.notes.len(), 1, "{:?}", found.notes);
        assert!(
            found.notes[0].contains("global vendor acme-tools"),
            "{:?}",
            found.notes
        );
        let by = format!("vendor:{}", project.id);
        assert!(
            found
                .unavailable
                .iter()
                .all(|u| u.shadowed_by.as_deref() == Some(by.as_str()))
        );
        let err = found.provider("hello").err().unwrap();
        assert_eq!(code(&err), "cli.command_unknown");
    }
    // A plugin of the project's name: that plugin only.
    let mut found = world.discover(None).unwrap();
    let names = BTreeMap::from([("hello".to_string(), "project".to_string())]);
    found.shadow(&[entry("other", OTHER)], &names);
    assert_eq!(found.plugins.len(), 1);
    assert_eq!(found.plugins[0].name, "greet");
    assert_eq!(found.notes.len(), 1);
    assert!(found.notes[0].contains("plugin hello of global:acme-tools"));
    let hello = found
        .unavailable
        .iter()
        .find(|u| u.name == "hello")
        .unwrap();
    assert_eq!(hello.shadowed_by.as_deref(), Some("project"));
    // A command that the project provides: the project's runs, with a note.
    let document = approved_in(&world.data, None).unwrap();
    let note = shadowed_command(&document, "greet", "plugin greet (vendor:lunar)").unwrap();
    assert!(
        note.contains("plugin greet of global:acme-tools provides it too"),
        "{note}"
    );
    assert!(shadowed_command(&document, "other", "plugin other (project)").is_none());
}

#[test]
fn hook_and_key_plugins_are_listed_unavailable_with_why() {
    let world = World::new("kinds");
    // Each provides a command too.
    let hooked = command_plugin("hooked", &["hooked"], &[], "hooks = [\"plan\"]");
    let keyed = "schema = 1\nname = \"tune\"\nversion = \"1.0.0\"\ncommands = [\"tune\"]\ntable = \"tune\"\n\n[entry]\nexec = [\"run.sh\"]\n\n[keys.\"tune.level\"]\ntype = \"int\"\ndescription = \"Level\"\nsince = \"1.0.0\"\n";
    world.vendor(
        "acme-tools",
        ACME,
        &[
            ("hello", command_plugin("hello", &["hello"], &[], "")),
            ("hooked", hooked),
            ("tune", keyed.to_string()),
        ],
    );
    let found = world.discover(None).unwrap();
    assert_eq!(found.plugins.len(), 1, "{:?}", found.unavailable);
    let reason = |name: &str| {
        found
            .unavailable
            .iter()
            .find(|u| u.name == name)
            .map(|u| u.reason.clone())
            .unwrap_or_default()
    };
    assert!(
        reason("hooked").contains("build hooks"),
        "{}",
        reason("hooked")
    );
    assert!(
        reason("tune").contains("profile keys"),
        "{}",
        reason("tune")
    );
    assert!(found.names().contains("tune"));
}

#[test]
fn a_plugin_that_reads_a_source_needs_a_project() {
    let world = World::new("reads");
    world.vendor(
        "acme-tools",
        ACME,
        &[
            (
                "reader",
                command_plugin("reader", &["reader"], &["vendor"], ""),
            ),
            ("hello", command_plugin("hello", &["hello"], &[], "")),
        ],
    );
    let mut found = world.discover(None).unwrap();
    found.outside_project();
    let err = found.provider("reader").err().unwrap();
    assert_eq!(code(&err), "project.not_found", "{err:#}");
    assert!(format!("{err:#}").contains("needs a project"), "{err:#}");
    assert!(found.provider("hello").unwrap().is_some());
    // In a project it is available.
    let found = world.discover(None).unwrap();
    assert!(found.provider("reader").unwrap().is_some());
}

#[test]
fn a_row_that_its_commit_does_not_give_is_unavailable() {
    let world = World::new("row");
    let text = command_plugin("hello", &["hello", "bye"], &[], "");
    let commit = world.vendor("acme-tools", ACME, &[("hello", text.clone())]);
    // The row approves fewer commands than the commit declares.
    let mut row = World::row("acme-tools", "hello", &text, &commit);
    row.commands = vec!["hello".to_string()];
    world.install(&[("acme-tools", ACME, "v1", &commit)], vec![row]);
    let found = world.discover(None).unwrap();
    assert!(found.plugins.is_empty());
    let err = found.provider("hello").err().unwrap();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    let message = format!("{err:#}");
    assert!(message.contains("in commands"), "{message}");
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor update --global acme-tools"]
    );
}

#[test]
fn a_row_that_its_commit_does_not_declare_is_unavailable() {
    let world = World::new("row-missing");
    let text = command_plugin("hello", &["hello"], &[], "");
    let commit = world.vendor("acme-tools", ACME, &[("hello", text.clone())]);
    let mut gone = World::row("acme-tools", "hello", &text, &commit);
    gone.name = "gone".to_string();
    gone.path = "p/gone".to_string();
    gone.commands = vec!["gone".to_string()];
    let kept = World::row("acme-tools", "hello", &text, &commit);
    world.install(&[("acme-tools", ACME, "v1", &commit)], vec![kept, gone]);
    let found = world.discover(None).unwrap();
    assert!(found.provider("hello").unwrap().is_some());
    let err = found.provider("gone").err().unwrap();
    assert!(
        format!("{err:#}").contains("does not declare it"),
        "{err:#}"
    );
}

#[test]
fn a_tag_moved_to_another_commit_makes_the_vendor_unavailable() {
    let world = World::new("tag-moved");
    let text = command_plugin("hello", &["hello"], &[], "");
    world.vendor("acme-tools", ACME, &[("hello", text)]);
    // The same plugin at another commit, under the same tag.
    world.commit(ACME, &[("other".to_string(), "x".to_string())], "v1");
    world.import(ACME, "v1");
    let found = world.discover(None).unwrap();
    assert!(found.plugins.is_empty());
    let err = found.provider("hello").err().unwrap();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(format!("{err:#}").contains("refs/tags/v1"), "{err:#}");
}

#[test]
fn a_bad_global_toml_or_a_missing_bare_repository_is_reported() {
    let world = World::new("bad");
    world.vendor(
        "acme-tools",
        ACME,
        &[("hello", command_plugin("hello", &["hello"], &[], ""))],
    );
    // The bare repository gone: the vendor's plugins, with why.
    remove_tree(&world.repository(ACME)).unwrap();
    let found = world.discover(None).unwrap();
    let err = found.provider("hello").err().unwrap();
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    // A file that does not check: the whole global part.
    let file = world.data.join(super::super::FILE);
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("schema = 1", "schema = 1\nextra = 1")).unwrap();
    let err = world.discover(None).err().unwrap();
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    assert_eq!(
        code(&approved_in(&world.data, None).err().unwrap()),
        "config.invalid"
    );
}

/// Discovery only reads: without `vendors` the vendor's plugins are
/// unavailable, and nothing is made in the data directory.
#[test]
fn discovery_in_a_project_makes_no_vendors_directory() {
    let world = World::new("no-vendors");
    let text = command_plugin("hello", &["hello"], &[], "");
    let commit = "0".repeat(40);
    let row = World::row("acme-tools", "hello", &text, &commit);
    world.install(&[("acme-tools", ACME, "v1", &commit)], vec![row]);
    let project = world.project();
    let found = world.discover(Some(&project.root)).unwrap();
    let err = found.provider("hello").err().unwrap();
    assert_eq!(code(&err), "config.invalid", "{err:#}");
    assert!(format!("{err:#}").contains("is missing"), "{err:#}");
    assert!(!world.data.join(super::super::VENDORS_DIR).exists());
}

#[test]
fn a_global_vendor_that_requires_another_is_unavailable() {
    let world = World::new("requires");
    let text = command_plugin("hello", &["hello"], &[], "");
    world.vendor("acme-tools", ACME, &[("hello", text)]);
    let work = world.work(ACME);
    let manifest = fs::read_to_string(work.join("vendor.toml")).unwrap();
    let required = manifest.replace("plugins =", "requires = [\"lunar\"]\nplugins =");
    let moved = world.commit(ACME, &[("vendor.toml".to_string(), required)], "v2");
    world.import(ACME, "v2");
    let mut rows = approved_in(&world.data, None).unwrap().plugin;
    for row in &mut rows {
        row.commit = moved.clone();
    }
    world.install(&[("acme-tools", ACME, "v2", &moved)], rows);
    let found = world.discover(None).unwrap();
    let err = found.provider("hello").err().unwrap();
    assert!(format!("{err:#}").contains("requires lunar"), "{err:#}");
}

/// Outside a project an output tree with features is refused: it indexes
/// only with the other repositories of a project. One without features
/// is installed.
#[test]
fn outside_a_project_an_output_tree_with_features_is_refused() {
    let Some(bwrap) = bwrap("outside_a_project_an_output_tree_with_features_is_refused") else {
        return;
    };
    let world = World::new("out-features");
    let export = "schema = 1\nname = \"export\"\nversion = \"1\"\ncommands = [\"export\"]\n\n[entry]\nexec = [\"export.sh\"]\n";
    let script = "#!/bin/sh\nmkdir -p \"$LUNAR_PLUGIN_OUT/out\"\nprintf '%s\\n' \"$NAMESPACE\" >\"$LUNAR_PLUGIN_OUT/out/vendor.toml\"\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":{},\"text\":\"done\"}' >\"$LUNAR_PLUGIN_OUT/result.json\"\n";
    let features = "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
    let plain = "schema = 1\nid = \"acme\"\nname = \"Acme\"\nvisibility = \"public\"\n\n[license]\nspdx = \"Apache-2.0\"\n";
    for (tree, refused) in [(features, true), (plain, false)] {
        let script = script.replace("\"$NAMESPACE\"", &format!("'{}'", tree.trim_end()));
        world.vendor_with(
            "acme-tools",
            ACME,
            &[("export", export.to_string())],
            &[("p/export/export.sh".to_string(), script)],
        );
        let mut found = world.discover(None).unwrap();
        found.outside_project();
        let plugin = found.provider("export").unwrap().unwrap();
        let dest = world.base.join(format!("dest-{refused}"));
        let result = run_out(
            &world,
            plugin,
            "export",
            bwrap.clone(),
            None,
            Some(dest.to_str().unwrap()),
        );
        if refused {
            let err = result.expect_err("a tree with features outside a project");
            assert_eq!(code(&err), "command.output_invalid", "{err:#}");
            assert!(format!("{err:#}").contains("in a project"), "{err:#}");
            assert!(!dest.exists());
        } else {
            assert_eq!(result.unwrap().exit, 0);
            assert!(dest.join("vendor.toml").is_file());
        }
    }
}

/// A project plugin shadows a global plugin of its name even when the
/// global one does not run anyway: list and show say so all the same.
#[test]
fn the_project_shadows_an_unavailable_global_plugin_by_name() {
    let world = World::new("shadow-unavailable");
    // A link in the plugin directory: it cannot be extracted.
    let work = world.work(ACME);
    fs::create_dir_all(work.join("p/hello")).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    symlink("run.sh", work.join("p/hello/link")).unwrap();
    world.vendor(
        "acme-tools",
        ACME,
        &[("hello", command_plugin("hello", &["hello"], &[], ""))],
    );
    let mut found = world.discover(None).unwrap();
    let hello = |found: &GlobalPlugins| {
        found
            .unavailable
            .iter()
            .find(|u| u.name == "hello")
            .cloned()
            .unwrap()
    };
    let reason = hello(&found).reason;
    assert!(reason.contains("cannot be extracted"), "{reason}");
    let names = BTreeMap::from([("hello".to_string(), "project".to_string())]);
    found.shadow(&[], &names);
    assert_eq!(hello(&found).shadowed_by.as_deref(), Some("project"));
    let note = "plugin hello of global:acme-tools";
    assert!(
        found.notes.iter().any(|n| n.contains(note)),
        "{:?}",
        found.notes
    );
}

/// In a project, a global plugin's feature entries are judged against the
/// project's vendor source only when it reads that source; otherwise the
/// build decides them. Outside a project there are no features, so the
/// entry is not met and a hard one keeps the plugin from running.
#[test]
fn a_feature_entry_is_judged_only_for_a_plugin_that_reads_the_vendor_source() {
    let world = World::new("requires-feature");
    let requires = "[[requires]]\nfeature = \"core/secret\"\n";
    world.vendor(
        "acme-tools",
        ACME,
        &[
            ("probe", command_plugin("probe", &["probe"], &[], requires)),
            (
                "reader",
                command_plugin("reader", &["reader"], &["vendor"], requires),
            ),
        ],
    );
    let found = world.discover(None).unwrap();
    let plugin = |name: &str| found.plugins.iter().find(|p| p.name == name).unwrap();
    let index = Ok(VendorIndex::default());
    let (judged, unmet) = found.judged(plugin("probe"), Source::Project(&index));
    assert_eq!(judged[0].met, None);
    assert_eq!(judged[0].why.as_deref(), Some("decided by the build"));
    assert_eq!(unmet, None);
    let (judged, unmet) = found.judged(plugin("reader"), Source::Project(&index));
    assert_eq!(judged[0].met, Some(false));
    let why = judged[0].why.clone().unwrap();
    assert!(why.contains("there is no feature core/secret"), "{why}");
    assert!(unmet.is_some());
    for name in ["probe", "reader"] {
        let (judged, unmet) = found.judged(plugin(name), Source::Outside);
        assert_eq!(judged[0].met, Some(false));
        let why = judged[0].why.clone().unwrap();
        assert!(why.contains("outside a project"), "{why}");
        let unmet = unmet.unwrap();
        assert!(unmet.contains("core/secret"), "{unmet}");
    }
}

/// In a project, the plugin asked about decides how the feature entries
/// of its whole closure are judged: a plugin that does not read the vendor
/// source learns nothing of the project's features, also through a
/// plugin it names, and a plugin that reads it is judged by all of them.
#[test]
fn the_plugin_asked_about_decides_how_its_closure_is_judged() {
    let world = World::new("requires-closure");
    let feature = "[[requires]]\nfeature = \"core/secret\"\n";
    let needs = |name: &str| format!("[[requires]]\nplugin = \"{name}\"\n");
    world.vendor(
        "acme-tools",
        ACME,
        &[
            (
                "front",
                command_plugin("front", &["front"], &[], &needs("back")),
            ),
            (
                "back",
                command_plugin("back", &["back"], &["vendor"], feature),
            ),
            (
                "outer",
                command_plugin("outer", &["outer"], &["vendor"], &needs("inner")),
            ),
            ("inner", command_plugin("inner", &["inner"], &[], feature)),
        ],
    );
    let found = world.discover(None).unwrap();
    let plugin = |name: &str| found.plugins.iter().find(|p| p.name == name).unwrap();
    let index = Ok(VendorIndex::default());
    let source = Source::Project(&index);
    // back reads the vendor source and its feature is absent: back does
    // not run. front does not read it: back counts as met for front,
    // which learns nothing of the feature.
    let (judged, unmet) = found.judged(plugin("back"), source);
    assert_eq!(judged[0].met, Some(false));
    assert!(unmet.is_some());
    let (judged, unmet) = found.judged(plugin("front"), source);
    assert_eq!(judged[0].met, Some(true), "{:?}", judged[0].why);
    assert_eq!(unmet, None);
    for entry in &judged {
        assert_eq!(entry.why, None, "{entry:?}");
        assert_eq!(entry.feature, None, "{entry:?}");
    }
    // outer reads it: inner's absent feature keeps outer from running.
    // inner does not read it: the build decides its feature.
    let (judged, unmet) = found.judged(plugin("outer"), source);
    assert_eq!(judged[0].met, Some(false));
    let why = judged[0].why.clone().unwrap();
    assert!(why.contains("there is no feature core/secret"), "{why}");
    assert!(unmet.is_some());
    let (judged, unmet) = found.judged(plugin("inner"), source);
    assert_eq!(judged[0].met, None);
    assert_eq!(unmet, None);
}

/// The scratch directory is always a new one: a directory already at its
/// name is left alone and another name is tried.
#[test]
fn the_scratch_directory_is_never_one_that_exists() {
    let world = World::new("scratch-new");
    let cache = super::super::plugin_cache_in(Some(world.cache.clone()), None).unwrap();
    let tmp = cache.join(SCRATCH_DIR);
    fs::create_dir_all(tmp.join("taken")).unwrap();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(tmp.join("taken"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(tmp.join("taken/mark"), "mark").unwrap();
    let names = |n: u32| ["taken", "fresh"][n.min(1) as usize].to_string();
    let dir = scratch_dir_named(&cache, names).unwrap();
    assert_eq!(dir, tmp.join("fresh"));
    assert!(tmp.join("taken/mark").exists());
    // Every name taken: no directory, and an error.
    let err = scratch_dir_named(&cache, |_| "taken".to_string()).unwrap_err();
    assert_eq!(code(&err), "config.invalid", "{err:#}");
}
