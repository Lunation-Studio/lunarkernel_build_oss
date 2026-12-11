// SPDX-License-Identifier: Apache-2.0
//! The approvals of vendor plugins across repositories ([`Approvals`]) and
//! the lock audit, on projects whose repositories are locked in local
//! clones: what a run reads of lunar's locked commit, and what a changed
//! URL takes away.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::build::check_all::{self, Request, Section, Status};
use crate::build::vendor::{self, VendorInput};
use crate::config::Project;
use crate::config::lock::Lock;
use crate::infra::home::Home;

const LUNAR_URL: &str = "https://example.invalid/lunar";
const EXTRAS_URL: &str = "https://example.invalid/extras";
const ACME_URL: &str = "https://example.invalid/acme";

/// A plugin with a plan hook and no entry permission.
const HOOK_PLUGIN: &str =
    "hooks = [\"plan\"]\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n";

const LUNAR_TOML: &str = "schema = 1\nid = \"lunar\"\nname = \"Lunar\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

/// lunar's member, which requires the vendor without features `extras`.
const MEMBER_TOML: &str = "schema = 1\nid = \"lunar-x\"\nname = \"Member\"\nnamespace = \"oems/x\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\", { id = \"extras\", features = false }]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

const EXTRAS_TOML: &str = "schema = 1\nid = \"extras\"\nname = \"Extras\"\nvisibility = \"public\"\nplugins = [\"tools/extra\"]\n\n[license]\nspdx = \"Apache-2.0\"\n";

const ACME_TOML: &str = "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n";

struct Yes;

impl crate::config::trust::Confirmer for Yes {
    fn ask(&self, _: &str, _: &str) -> bool {
        true
    }
}

/// A project below a scratch directory whose repositories are git
/// clones beside it, each standing in for its URL.
struct Case {
    base: PathBuf,
    home: Home,
    remotes: crate::index::Remotes,
}

impl Case {
    /// The project with the entries `entries` (`(id, url)`, each cloned
    /// in `../<id>`), each URL trusted with `features = true` and
    /// `plugins = "sandbox"`.
    fn new(name: &str, entries: &[(&str, &str)]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "lunar-test-approvals-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&base);
        let vendors = entries
            .iter()
            .map(|(id, url)| format!("{{ id = \"{id}\", local = \"../{id}\", url = \"{url}\" }}"))
            .collect::<Vec<_>>()
            .join(", ");
        let case = Self {
            home: Home::new(base.join("home")),
            base,
            remotes: crate::index::Remotes::default(),
        };
        write(
            &case.root(),
            "lunar.toml",
            &format!(
                "vendor = [{vendors}]\n\n[general]\ngenerate_modinfo = false\n\n[release]\nname = \"fixture\"\ngki = {{ package_prefix = \"Fixture-GKI\", public_repo = \"example/gki\" }}\nogki = {{ install_warning = \"For fixture devices.\", package_prefix = \"Fixture-OGKI\", public_repo = \"example/ogki\" }}\n"
            ),
        );
        write(
            &case.root(),
            "toolchains.toml",
            crate::tool::project_template::TOOLCHAINS,
        );
        case.trust(&entries.iter().map(|(_, url)| *url).collect::<Vec<_>>());
        case.home.ensure().unwrap();
        case
    }

    fn root(&self) -> PathBuf {
        self.base.join("project")
    }

    fn project(&self) -> Project {
        Project::load(&self.root()).unwrap()
    }

    fn repo(&self, id: &str) -> PathBuf {
        self.base.join(id)
    }

    /// trust.toml with `features = true` and `plugins = "sandbox"` for
    /// each of `urls`.
    fn trust(&self, urls: &[&str]) {
        let rows = urls
            .iter()
            .map(|url| {
                format!(
                    "  {{\n    features = true,\n    plugins = \"sandbox\",\n    url = \"{}\",\n  }},\n",
                    url.trim_start_matches("https://")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        write(
            &self.root(),
            "trust.toml",
            &format!("schema = 1\n\ntrusted = [\n{rows}]\n"),
        );
    }

    /// Commits the files of repository `id` on `main` and stands it in
    /// for `url`.
    fn commit(&mut self, id: &str, url: &str) {
        let repo = self.repo(id);
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "fixture"]);
        self.remotes.stand_in(url, &repo);
    }

    fn lock(&self) {
        vendor::lock_with(&self.project(), &self.home, Some(&Yes), &self.remotes)
            .unwrap_or_else(|err| panic!("{err:#}"));
    }

    /// The hook plugins of a build that reads lunar's repository from the
    /// working tree `dir`, each with why it may not run.
    fn hooks(&self, dir: &Path) -> Vec<(String, Option<String>)> {
        let project = self.project();
        let index = vendor::index(
            &project,
            &self.home,
            &VendorInput::locked().with_tree(crate::config::LUNAR_VENDOR, dir),
        )
        .unwrap_or_else(|err| panic!("{err:#}"));
        super::HookPlugins::load(&project, &self.home, &index)
            .unwrap_or_else(|err| panic!("{err:#}"))
            .plugins
            .into_iter()
            .map(|hook| (hook.plugin.name, hook.problem))
            .collect()
    }

    /// The lock section of `lunar check --all` with lunar's repository
    /// read from the working tree `dir`.
    fn lock_section(&self, dir: &Path) -> check_all::SectionResult {
        let project = self.project();
        let lock = Lock::load(&project.root).unwrap();
        let all = check_all::run(
            &project,
            &self.home,
            &Request {
                lock: &lock,
                vendor: &VendorInput::locked().with_tree(crate::config::LUNAR_VENDOR, dir),
                strict: false,
                offline: true,
                only: &[Section::Lock],
                today: crate::source::version::Date::today_utc(),
            },
        )
        .unwrap_or_else(|err| panic!("{err:#}"));
        all.sections.into_iter().next().unwrap()
    }

    /// Moves lunar's local clone away, as on a machine whose clone lacks
    /// the locked commit, and returns where its working tree now is.
    fn lose_lunar_clone(&self) -> PathBuf {
        let tree = self.base.join("lunar-tree");
        fs::rename(self.repo(crate::config::LUNAR_VENDOR), &tree).unwrap();
        tree
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A plugin `name` with a plan hook at `dir` of repository `repo`.
fn hook_plugin(repo: &Path, dir: &str, name: &str) {
    write(
        repo,
        &format!("{dir}/plugin.toml"),
        &format!("name = \"{name}\"\n{HOOK_PLUGIN}"),
    );
    write(repo, &format!("{dir}/run.sh"), "#!/bin/sh\n");
}

/// lunar's repository with the member `lunar-x`, which requires `extras`,
/// a vendor without features with a hook plugin that acts on lunar-x.
fn lunar_with_extras(name: &str) -> Case {
    let mut case = Case::new(
        name,
        &[
            (crate::config::LUNAR_VENDOR, LUNAR_URL),
            ("extras", EXTRAS_URL),
        ],
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(
        &lunar,
        "vendor.toml",
        &format!("{LUNAR_TOML}members = [\"oems/x\"]\n"),
    );
    write(&lunar, "oems/x/vendor.toml", MEMBER_TOML);
    let extras = case.repo("extras");
    write(&extras, "vendor.toml", EXTRAS_TOML);
    hook_plugin(&extras, "tools/extra", "extra");
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.commit("extras", EXTRAS_URL);
    case.lock();
    case
}

#[test]
fn a_plugin_of_a_vendor_without_features_beside_lunar_alone_reads_no_locked_commit_of_lunar() {
    let case = lunar_with_extras("alone");
    let lock = Lock::load(&case.root()).unwrap();
    assert_eq!(lock.plugin("extra").unwrap().scope, ["lunar-x"]);
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    assert_eq!(case.hooks(&lunar), [("extra".to_string(), None)]);
    // Without lunar's clone, a build from lunar's working tree runs the
    // plugin all the same: no vendor can move to another repository.
    let tree = case.lose_lunar_clone();
    assert_eq!(case.hooks(&tree), [("extra".to_string(), None)]);
    // A changed URL of lunar's repository is not inherited.
    let toml = case.root().join("lunar.toml");
    let text = fs::read_to_string(&toml).unwrap();
    fs::write(
        &toml,
        text.replace(LUNAR_URL, "https://example.invalid/moved"),
    )
    .unwrap();
    case.trust(&["https://example.invalid/moved", EXTRAS_URL]);
    let found = case.hooks(&tree);
    let problem = found[0].1.as_deref().unwrap_or_default();
    assert!(
        problem.contains(
            "plugin extra would act on vendor lunar-x, whose repository lunar.lock locks at another URL than lunar.toml gives it now"
        ),
        "{found:?}"
    );
}

#[test]
fn the_lock_audit_of_lunar_alone_reads_lunars_commit_only_for_vendors_without_features() {
    let mut case = Case::new("audit", &[(crate::config::LUNAR_VENDOR, LUNAR_URL)]);
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(
        &lunar,
        "vendor.toml",
        &format!("{LUNAR_TOML}plugins = [\"tools/own\"]\n"),
    );
    hook_plugin(&lunar, "tools/own", "own");
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.lock();
    let lock = Lock::load(&case.root()).unwrap();
    assert!(lock.plugin("own").unwrap().scope.is_empty());
    let before = case.lock_section(&lunar);
    assert_eq!(before.status, Status::Pass, "{before:?}");
    // lunar's row records nothing by construction: the audit needs no
    // commit of lunar's.
    let tree = case.lose_lunar_clone();
    let after = case.lock_section(&tree);
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

#[test]
fn a_plugin_of_lunar_loses_its_approval_when_lunars_url_changes() {
    let mut case = Case::new(
        "url",
        &[(crate::config::LUNAR_VENDOR, LUNAR_URL), ("acme", ACME_URL)],
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(
        &lunar,
        "vendor.toml",
        &format!("{LUNAR_TOML}plugins = [\"tools/own\"]\n"),
    );
    hook_plugin(&lunar, "tools/own", "own");
    write(&case.repo("acme"), "vendor.toml", ACME_TOML);
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.commit("acme", ACME_URL);
    case.lock();
    let lock = Lock::load(&case.root()).unwrap();
    assert_eq!(lock.plugin("own").unwrap().scope, ["acme"]);
    assert_eq!(case.hooks(&lunar), [("own".to_string(), None)]);
    // lunar.toml moves lunar's repository to a new URL, and nobody locks
    // again: the build reads lunar's working tree, whose URL nothing else
    // compares with its row.
    let moved = "https://example.invalid/moved";
    let toml = case.root().join("lunar.toml");
    let text = fs::read_to_string(&toml).unwrap();
    fs::write(&toml, text.replace(LUNAR_URL, moved)).unwrap();
    case.trust(&[moved, ACME_URL]);
    let found = case.hooks(&lunar);
    let problem = found[0].1.as_deref().unwrap_or_default();
    assert!(
        problem.contains(
            "plugin own would act on vendor acme, which lunar.lock does not record for it"
        ),
        "{found:?}"
    );
}

#[test]
fn the_index_of_another_repository_alone_has_that_repository_as_its_source() {
    let mut case = Case::new(
        "entry",
        &[(crate::config::LUNAR_VENDOR, LUNAR_URL), ("acme", ACME_URL)],
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(&lunar, "vendor.toml", LUNAR_TOML);
    write(&case.repo("acme"), "vendor.toml", ACME_TOML);
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.commit("acme", ACME_URL);
    let project = case.project();
    let parts = || {
        vec![
            crate::build::index::VendorIndex::part_from_dir(&lunar).unwrap(),
            crate::build::index::VendorIndex::part_from_dir(&case.repo("acme")).unwrap(),
        ]
    };
    let entry = |index: &crate::build::index::VendorIndex, repo: &str| {
        super::super::vendor::repository_entry(&project, index, repo)
            .unwrap()
            .id
            .clone()
    };
    // acme alone, as a command about acme reads it: acme's entry, whose
    // URL caps its plugins and whose lock row approves them.
    let acme = crate::build::index::VendorIndex::compose_one(parts(), "acme")
        .unwrap()
        .unwrap();
    assert_eq!(acme.parts().len(), 1);
    assert_eq!(entry(&acme, "acme"), "acme");
    // lunar's alone is lunar's entry, whatever its root vendor's ID.
    let alone = crate::build::index::VendorIndex::compose(vec![
        crate::build::index::VendorIndex::part_from_dir(&lunar).unwrap(),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(entry(&alone, "other"), crate::config::LUNAR_VENDOR);
    let both = crate::build::index::VendorIndex::compose(parts())
        .unwrap()
        .unwrap();
    assert_eq!(entry(&both, "acme"), "acme");
}

/// lunar's repository and acme's, each with a hook plugin (`own` of
/// lunar, `far` of acme) that acts on the other one, locked.
fn lunar_and_acme(name: &str) -> Case {
    let mut case = Case::new(
        name,
        &[(crate::config::LUNAR_VENDOR, LUNAR_URL), ("acme", ACME_URL)],
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(
        &lunar,
        "vendor.toml",
        &format!("{LUNAR_TOML}plugins = [\"tools/own\"]\n"),
    );
    hook_plugin(&lunar, "tools/own", "own");
    let acme = case.repo("acme");
    write(
        &acme,
        "vendor.toml",
        &format!("{ACME_TOML}plugins = [\"acme/tools/far\"]\n"),
    );
    hook_plugin(&acme, "acme/tools/far", "far");
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.commit("acme", ACME_URL);
    case.lock();
    case
}

/// The hook plugins of a build that reads repository `id` from the
/// working tree `dir`, by name.
fn hooks_with_tree(case: &Case, id: &str, dir: &Path) -> Vec<(String, Option<String>)> {
    let project = case.project();
    let index = vendor::index(
        &project,
        &case.home,
        &VendorInput::locked().with_tree(id, dir),
    )
    .unwrap_or_else(|err| panic!("{err:#}"));
    let mut found: Vec<_> = super::HookPlugins::load(&project, &case.home, &index)
        .unwrap_or_else(|err| panic!("{err:#}"))
        .plugins
        .into_iter()
        .map(|hook| (hook.plugin.name, hook.problem))
        .collect();
    found.sort();
    found
}

#[test]
fn a_repository_whose_locked_commit_cannot_be_read_approves_nothing_across_repositories() {
    let case = lunar_and_acme("unreadable");
    let lock = Lock::load(&case.root()).unwrap();
    assert_eq!(lock.plugin("own").unwrap().scope, ["acme"]);
    assert_eq!(
        lock.plugin("far").unwrap().scope,
        [crate::config::LUNAR_VENDOR]
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    assert_eq!(
        hooks_with_tree(&case, crate::config::LUNAR_VENDOR, &lunar),
        [("far".to_string(), None), ("own".to_string(), None)]
    );
    // Without lunar's clone, which vendors lunar's repository held at its
    // locked commit is unknown: acme's plugin may not act on lunar's.
    let tree = case.lose_lunar_clone();
    let found = hooks_with_tree(&case, crate::config::LUNAR_VENDOR, &tree);
    assert_eq!(found[1], ("own".to_string(), None));
    let problem = found[0].1.as_deref().unwrap_or_default();
    assert!(
        problem.contains("plugin far would act on vendor lunar, which lunar.lock records for it in another repository"),
        "{found:?}"
    );
}

#[test]
fn a_repository_whose_kind_cannot_be_read_at_its_locked_commit_owns_no_vendor() {
    let case = lunar_and_acme("kind");
    let project = case.project();
    let lock = Lock::load(&case.root()).unwrap();
    let tmp = case.home.tmp_dir().unwrap();
    let owners = crate::build::vendor_graph::owners_at(&project, &tmp, &lock);
    assert_eq!(
        owners.urls.keys().collect::<Vec<_>>(),
        ["acme", crate::config::LUNAR_VENDOR]
    );
    // Without acme's clone, whether acme's repository had features at its
    // locked commit is unknown: it owns no vendor, not even its root one.
    fs::rename(case.repo("acme"), case.base.join("acme-tree")).unwrap();
    let owners = crate::build::vendor_graph::owners_at(&project, &tmp, &lock);
    assert_eq!(
        owners.urls.keys().collect::<Vec<_>>(),
        [crate::config::LUNAR_VENDOR]
    );
}

#[test]
fn the_keys_of_a_vendor_without_features_count_as_the_commands_lock_has_them() {
    let mut case = Case::new(
        "keys",
        &[
            (crate::config::LUNAR_VENDOR, LUNAR_URL),
            ("extras", EXTRAS_URL),
        ],
    );
    let lunar = case.repo(crate::config::LUNAR_VENDOR);
    write(
        &lunar,
        "vendor.toml",
        &format!("{LUNAR_TOML}members = [\"oems/x\"]\n"),
    );
    write(&lunar, "oems/x/vendor.toml", MEMBER_TOML);
    let extras = case.repo("extras");
    write(&extras, "vendor.toml", EXTRAS_TOML);
    write(
        &extras,
        "tools/extra/plugin.toml",
        "name = \"extra\"\nschema = 1\ntable = \"fx\"\nversion = \"2\"\n\n[keys.\"fx.on\"]\ntype = \"bool\"\ndescription = \"K\"\nsince = \"1.0.0\"\n",
    );
    case.commit(crate::config::LUNAR_VENDOR, LUNAR_URL);
    case.commit("extras", EXTRAS_URL);
    case.lock();
    let project = case.project();
    let index = vendor::index(&project, &case.home, &VendorInput::locked())
        .unwrap_or_else(|err| panic!("{err:#}"));
    // lunar.lock loses the plugin's row after the command read it: the
    // command counts the plugin as the lock it read has it.
    let mut lock = Lock::load(&case.root()).unwrap();
    assert!(lock.plugin("extra").is_some());
    lock.plugins.retain(|row| row.name != "extra");
    lock.save_with(&case.root(), Some(&Yes)).unwrap();
    let registry = crate::plugin::keys::Registry::for_build(&project, &index)
        .unwrap_or_else(|err| panic!("{err:#}"));
    assert!(
        registry.get("fx.on").is_some(),
        "{:?}",
        registry.unlocked_note("fx.on")
    );
}
