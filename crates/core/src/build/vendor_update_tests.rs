// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor update` and `lunar vendor remove` end to end, in the
//! world of the `lunar vendor add` tests.

use super::*;
use crate::build::vendor_change::update::{UpdateOptions, UpdateReport, remove_with, update_with};

/// A plugin.toml that registers a profile key and runs nothing
/// (permission none).
fn keys_plugin_toml(name: &str) -> String {
    format!(
        "schema = 1\nname = \"{name}\"\nversion = \"1\"\ntable = \"tune\"\n\n[keys.\"tune.level\"]\ntype = \"int\"\ndescription = \"d\"\nsince = \"1.0.0\"\n"
    )
}

fn keys_plugin(name: &str) -> DerivedPlugin {
    DerivedPlugin {
        permission: Permission::None,
        entry: None,
        table: Some("tune".to_string()),
        keys: vec!["tune.level".to_string()],
        ..derived_plugin(name, EntryKind::Exec)
    }
}

impl World {
    fn cache_dir(&self) -> PathBuf {
        self.index.dir.join("cache/lunar/index")
    }

    fn update_options(
        &self,
        options: &UpdateOptions,
        confirmer: Option<&dyn Confirmer>,
    ) -> anyhow::Result<UpdateReport> {
        let sources = Sources {
            cache: Cache::at(self.cache_dir()),
            remotes: &self.index.remotes,
        };
        update_with(
            &Project::load(&self.root).unwrap(),
            &self.home,
            options,
            confirmer,
            &sources,
        )
    }

    fn update(
        &self,
        ids: &[&str],
        confirmer: Option<&dyn Confirmer>,
    ) -> anyhow::Result<UpdateReport> {
        self.update_options(
            &UpdateOptions {
                ids: ids.iter().map(|id| id.to_string()).collect(),
                ..UpdateOptions::default()
            },
            confirmer,
        )
    }

    fn remove(
        &self,
        id: &str,
        confirmer: Option<&dyn Confirmer>,
    ) -> anyhow::Result<super::super::RemoveReport> {
        remove_with(
            &Project::load(&self.root).unwrap(),
            &self.home,
            id,
            confirmer,
            &self.index.remotes,
        )
    }

    /// Commits `files` in `work`, tags the commit `tag` and pushes both;
    /// its commit.
    fn release(&self, work: &Path, files: &[(&str, String)], tag: &str) -> String {
        for (path, text) in files {
            write(work, path, text);
        }
        git(work, &["add", "-A"]);
        git(work, &["commit", "-q", "-m", tag]);
        git(work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        self.tag(work, tag)
    }

    /// Trusts `url` with plugins up to `level`.
    fn trust_at(&self, url: &str, level: PluginLevel) {
        let mut trust = Trust::load(&self.root).unwrap();
        trust.add(&crate::config::trust::normalize(url).unwrap(), Some(level));
        trust.save(&self.root).unwrap();
    }

    /// A vendor without features `id` at `url` that requires the vendor
    /// without features `dep`, with one plugin, released as v1.
    fn requiring(&mut self, id: &str, url: &str, dep: &str) -> PathBuf {
        let plugin = format!("{id}-probe");
        let work = self.repo(
            url,
            &[
                (
                    "vendor.toml",
                    plugins_vendor_toml(
                        id,
                        &format!(
                            "requires = [\"lunar\", {{ id = \"{dep}\", features = false }}]\n"
                        ),
                        &format!("p/{plugin}"),
                    ),
                ),
                (&format!("p/{plugin}/plugin.toml"), plugin_toml(&plugin)),
                (&format!("p/{plugin}/run.sh"), "#!/bin/sh\n".to_string()),
            ],
        );
        let commit = self.tag(&work, "v1");
        let mut release = row("v1", &commit, Kind::Plugins);
        release.requires = vec![VendorDep::Hard("lunar".to_string()), plugins_dep(dep)];
        release.plugins = vec![derived_plugin(&plugin, EntryKind::Exec)];
        self.publish(id, url, vec![release]);
        work
    }

    /// `lunar vendor lock` with the index cache, as a user's lunar reads it.
    fn lock_with_cache(&self) -> anyhow::Result<()> {
        let project = Project::load(&self.root).unwrap();
        crate::build::vendor_index::with_cache(&self.cache_dir(), || {
            vendor::lock_with(&project, &self.home, None, &self.index.remotes)
        })
        .map(drop)
    }
}

/// The text of `err` from `start` to the end of the first `  },\n` after
/// it.
fn entry_block(err: &str, start: &str) -> String {
    let at = err.find(start).unwrap_or_else(|| panic!("{err}")) + start.len();
    let end = at + err[at..].find("  },\n").unwrap() + "  },\n".len();
    err[at..end].to_string()
}

/// lunar.toml with `block` added at the end of its vendor list.
fn with_entry(toml: &str, block: &str) -> String {
    let list = toml.find("\nvendor = [\n").unwrap();
    let end = list + toml[list..].find("\n]\n").unwrap() + 1;
    format!("{}{block}{}", &toml[..end], &toml[end..])
}

/// lunar.toml with the tag of vendor `id` replaced by `tag`.
fn with_tag(toml: &str, id: &str, tag: &str) -> String {
    let at = toml.find(&format!("id = \"{id}\"")).unwrap();
    let rest = &toml[at..];
    let tag_at = at + rest.find("tag = \"").unwrap();
    let tag_end = tag_at + toml[tag_at..].find(",\n").unwrap();
    format!("{}tag = \"{tag}\"{}", &toml[..tag_at], &toml[tag_end..])
}

#[test]
fn an_update_prints_the_differences_and_a_raised_permission_needs_a_yes() {
    let mut world = World::new("up-permission");
    world.lunar("");
    let plugin = "lunar-plugins-probe";
    let work = world.repo(
        PLUGINS_URL,
        &[
            (
                "vendor.toml",
                plugins_vendor_toml(
                    "lunar-plugins",
                    "requires = [\"lunar\"]\n",
                    &format!("p/{plugin}"),
                ),
            ),
            (&format!("p/{plugin}/plugin.toml"), keys_plugin_toml(plugin)),
        ],
    );
    let v1 = world.tag(&work, "v1");
    let mut first = row("v1", &v1, Kind::Plugins);
    first.requires = vec![VendorDep::Hard("lunar".to_string())];
    first.plugins = vec![keys_plugin(plugin)];
    world.publish("lunar-plugins", PLUGINS_URL, vec![first.clone()]);
    world.trust(LUNAR_URL);
    world.trust_at(PLUGINS_URL, PluginLevel::None);
    // Its keys act on lunar: confirmed once.
    world
        .add(&["lunar", "lunar-plugins"], Some(&Answer::new(true)))
        .unwrap();
    // v2 runs the plugin in the sandbox.
    let v2 = world.release(
        &work,
        &[
            (&format!("p/{plugin}/plugin.toml"), plugin_toml(plugin)),
            (&format!("p/{plugin}/run.sh"), "#!/bin/sh\n".to_string()),
        ],
        "v2",
    );
    let mut second = row("v2", &v2, Kind::Plugins);
    second.requires = first.requires.clone();
    second.plugins = vec![derived_plugin(plugin, EntryKind::Exec)];
    world.publish("lunar-plugins", PLUGINS_URL, vec![first, second]);

    // Without a terminal the raised permission is refused.
    let before = world.files();
    let err = world.update(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(world.files(), before);
    // A no writes nothing either; a yes writes the lock and the tag.
    let no = Answer::new(false);
    assert_eq!(
        code(&world.update(&["lunar-plugins"], Some(&no)).unwrap_err()),
        "trust.declined"
    );
    assert_eq!(world.files(), before);
    let yes = Answer::new(true);
    let report = world.update(&["lunar-plugins"], Some(&yes)).unwrap();
    let shown = yes.shown.lock().unwrap().clone();
    for line in [
        "update vendor lunar-plugins: https://github.com/lunar-example/lunar-plugins from tag v1 to tag v2",
        "  differences, as index lunar lists the releases:\n",
        "plugin lunar-plugins-probe: permission none -> sandbox",
        "plugin lunar-plugins-probe: profile keys [tune.level] -> []",
    ] {
        assert!(shown.contains(line), "{shown}");
    }
    let updated = &report.updated[0];
    assert_eq!(
        (updated.previous_tag.as_str(), updated.tag.as_str()),
        ("v1", "v2")
    );
    assert_eq!(updated.previous_commit.as_deref(), Some(v1.as_str()));
    assert_eq!(updated.commit, v2);
    assert!(
        updated
            .changes
            .contains(&"plugin lunar-plugins-probe: permission none -> sandbox".to_string()),
        "{:?}",
        updated.changes
    );
    assert_eq!(report.written, ["trust.toml", "lunar.lock", "lunar.toml"]);
    // The existing clone is not checked out: the command says how.
    let clone = world.base.join("lunar-plugins");
    assert_eq!(head(&clone), v1);
    assert_eq!(report.next.len(), 1, "{:?}", report.next);
    assert!(
        report.next[0].ends_with(&format!("checkout --detach {v2}")),
        "{:?}",
        report.next
    );
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar-plugins").unwrap().commit, v2);
    assert_eq!(
        lock.vendor("lunar-plugins").unwrap().tag.as_deref(),
        Some("v2")
    );
    let toml = world.text("lunar.toml").unwrap();
    assert!(toml.contains("tag = \"v2\""), "{toml}");
    world.lock_unchanged();
    // Nothing more to do: nothing is written.
    let before = world.files();
    let report = world.update(&[], None).unwrap();
    assert_eq!(report.current, ["lunar", "lunar-plugins"]);
    assert!(report.updated.is_empty() && report.written.is_empty());
    assert_eq!(world.files(), before);
}

/// lunar and lunar-plugins (v1, requiring lunar) added, and a v2 of
/// lunar-plugins that requires tools, which the index lists.
fn world_with_a_new_requirement(name: &str) -> (World, String, String) {
    world_with_v2(
        name,
        "requires = [\"lunar\", { id = \"tools\", features = false }]",
    )
}

/// lunar and lunar-plugins v1 added, tools listed in the index, and a
/// release v2 of lunar-plugins whose index row hard-requires tools; the
/// `requires` line of its real vendor.toml is `requires`.
fn world_with_v2(name: &str, requires: &str) -> (World, String, String) {
    let mut world = World::new(name);
    world.lunar("");
    let (work, _) = world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    let (_, tools) = world.plugins("tools", TOOLS_URL, "lunar", false);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let first = Lock::load(&world.root).unwrap();
    let v1 = first.vendor("lunar-plugins").unwrap().commit.clone();
    let text = fs::read_to_string(work.join("vendor.toml")).unwrap();
    let v2 = world.release(
        &work,
        &[
            (
                "vendor.toml",
                text.replace("requires = [\"lunar\"]", requires),
            ),
            ("v2.txt", "v2\n".to_string()),
        ],
        "v2",
    );
    let mut old = row("v1", &v1, Kind::Plugins);
    old.requires = vec![VendorDep::Hard("lunar".to_string())];
    old.plugins = vec![derived_plugin("lunar-plugins-probe", EntryKind::Exec)];
    let mut new = row("v2", &v2, Kind::Plugins);
    new.requires = vec![VendorDep::Hard("lunar".to_string()), plugins_dep("tools")];
    new.plugins = old.plugins.clone();
    world.publish("lunar-plugins", PLUGINS_URL, vec![old, new]);
    (world, v2, tools)
}

#[test]
fn an_update_adds_what_the_new_release_requires_to_lunar_toml() {
    let (world, v2, tools) = world_with_a_new_requirement("up-requires");
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.updated[0].commit, v2);
    assert!(
        report.updated[0]
            .changes
            .contains(&"requires [lunar] -> [lunar, tools (without features)]".to_string()),
        "{:?}",
        report.updated[0].changes
    );
    let added: Vec<(&str, bool)> = report
        .added
        .iter()
        .map(|a| (a.id.as_str(), a.created))
        .collect();
    assert_eq!(added, [("tools", true)]);
    // The new clone is checked out, the existing one is not.
    assert_eq!(head(&world.base.join("tools")), tools);
    assert_eq!(report.next.len(), 1, "{:?}", report.next);
    let toml = world.text("lunar.toml").unwrap();
    assert!(
        toml.contains("    id = \"tools\",\n    local = \"../tools\",\n    tag = \"v1\",\n"),
        "{toml}"
    );
    // The next command loads the project with it.
    world.lock_unchanged();
    let project = Project::load(&world.root).unwrap();
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("tools").unwrap().commit, tools);
    crate::config::trust::check(&project, &lock, &Trust::load(&world.root).unwrap()).unwrap();
}

#[test]
fn an_update_that_fails_before_lunar_toml_prints_the_change_to_write() {
    let (world, v2, _) = world_with_a_new_requirement("up-fault");
    let toml = world.text("lunar.toml").unwrap();
    let err = with_fault(Fault::BeforeToml, || world.update(&["lunar-plugins"], None)).unwrap_err();
    assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
    // The clone of the added tools is new: its checkout, then the check.
    let next = error_report(&err).next;
    assert_eq!(next.len(), 2, "{next:?}");
    assert!(next[0].contains("/tools' checkout --detach "), "{next:?}");
    assert_eq!(next[1], "lunar vendor show");
    let text = format!("{err:#}");
    assert!(
        text.contains("lunar.lock written; lunar.toml not written"),
        "{text}"
    );
    assert_eq!(world.text("lunar.toml").unwrap(), toml);
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar-plugins")
            .unwrap()
            .commit,
        v2
    );
    // The printed change, copied in, makes lunar.toml agree with the lock.
    assert!(
        text.contains("in the entry of vendor lunar-plugins of the vendor list of lunar.toml, replace the tag:\n\n    tag = \"v2\",\n"),
        "{text}"
    );
    let block = entry_block(&text, "add to the vendor list of lunar.toml:\n\n");
    let edited = with_entry(&with_tag(&toml, "lunar-plugins", "v2"), &block);
    fs::write(world.root.join("lunar.toml"), edited).unwrap();
    world.lock_unchanged();
}

/// `vendor update` and `vendor remove` read lunar's vendors (and their
/// `requires`) at its locked commit only once trust.toml has its URL with
/// `features = true`: without it both are refused with the command that
/// adds the flag, even with a terminal, and nothing is asked or written.
#[test]
fn an_update_or_a_removal_without_the_flag_for_lunar_is_refused_first() {
    const GRANT: &str = "lunar trust add 'github.com/lunar-example/vendor' --features";
    let yes = Answer::new(true);
    let (world, _, _) = world_with_a_new_requirement("up-features");
    without_features(&world);
    let before = world.files();
    let refused = |err: anyhow::Error| {
        let report = error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains(
                "vendor lunar: github.com/lunar-example/vendor puts code into the kernel build"
            ),
            "{err:#}"
        );
        assert_eq!(report.next, [GRANT]);
    };
    refused(world.update(&["lunar-plugins"], Some(&yes)).unwrap_err());
    assert_eq!(world.files(), before);
    refused(world.remove("lunar-plugins", Some(&yes)).unwrap_err());
    assert_eq!(world.files(), before);
    assert!(yes.shown.lock().unwrap().is_empty());
    // As `next` says: then the removal goes through.
    world.run_trust_commands(&[GRANT.to_string()]);
    world.remove("lunar-plugins", None).unwrap();
    assert!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar-plugins")
            .is_none()
    );
}

#[test]
fn a_moved_tag_is_recovered_with_vendor_update() {
    let (world, v2, _) = world_with_a_new_requirement("up-moved");
    // The tag v1 of the local clone of lunar-plugins moves.
    let clone = world.base.join("lunar-plugins");
    let v1 = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar-plugins")
        .unwrap()
        .commit
        .clone();
    git(&clone, &["checkout", "-q", "--detach", &v1]);
    write(
        &clone,
        "p/lunar-plugins-probe/run.sh",
        "#!/bin/sh\necho moved\n",
    );
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "moved"]);
    git(&clone, &["tag", "-f", "v1"]);
    let before = world.files();
    let err = world.lock_with_cache().unwrap_err();
    assert_eq!(code(&err), "vendor.tag_moved", "{err:#}");
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor update lunar-plugins"]
    );
    assert_eq!(world.files(), before);
    // As the error says: a release that the index checked, v2.
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.updated[0].tag, "v2");
    assert_eq!(report.updated[0].commit, v2);
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(
        lock.vendor("lunar-plugins").unwrap().tag.as_deref(),
        Some("v2")
    );
    assert!(lock.plugin("lunar-plugins-probe").is_some());
    world.lock_with_cache().unwrap();
    world.lock_unchanged();
}

#[test]
fn a_moved_tag_of_the_only_release_is_deleted_by_hand_then_imported() {
    let mut world = World::new("up-moved-only");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let clone = world.base.join("lunar-plugins");
    let v1 = head(&clone);
    write(
        &clone,
        "p/lunar-plugins-probe/run.sh",
        "#!/bin/sh\necho moved\n",
    );
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "moved"]);
    git(&clone, &["tag", "-f", "v1"]);
    assert_eq!(
        code(&world.lock_with_cache().unwrap_err()),
        "vendor.tag_moved"
    );
    // The index lists v1 only: the local tag is never replaced, and the
    // error says how to check and delete it.
    let before = world.files();
    let err = world.update(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert_eq!(world.files(), before);
    let report = error_report(&err);
    let hint = report.hint.clone().unwrap_or_default();
    let dir = crate::config::trust::shell_quote(&clone.display().to_string());
    let delete = format!("git -C {dir} tag -d v1");
    assert!(hint.contains(&delete), "{hint}");
    assert!(
        hint.contains("lunar vendor update lunar-plugins --tag <tag>"),
        "{hint}"
    );
    assert_eq!(report.next[0], format!("git -C {dir} show -s refs/tags/v1"));
    // As the hint says.
    git(&clone, &["tag", "-d", "v1"]);
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.updated[0].commit, v1);
    assert!(report.written.is_empty(), "{:?}", report.written);
    assert_eq!(world.files(), before);
    assert_eq!(git(&clone, &["rev-parse", "refs/tags/v1^{commit}"]), v1);
    world.lock_with_cache().unwrap();
    world.lock_unchanged();
}

#[test]
fn update_skips_entries_without_a_tag_or_an_index_and_checks_its_arguments() {
    let mut world = World::new("up-skip");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    // Two entries written by hand: one without a tag, one with a tag that
    // no index lists.
    let toml = world.text("lunar.toml").unwrap();
    let edited = with_entry(
        &toml,
        "  {\n    id = \"mine\",\n    local = \"../mine\",\n    url = \"https://example.com/mine\",\n  },\n  {\n    id = \"theirs\",\n    local = \"../theirs\",\n    tag = \"v3\",\n    url = \"https://example.com/theirs\",\n  },\n",
    );
    fs::write(world.root.join("lunar.toml"), &edited).unwrap();
    let before = world.files();
    let report = world.update(&[], None).unwrap();
    assert_eq!(report.current, ["lunar"]);
    let skipped: Vec<(&str, &str)> = report
        .skipped
        .iter()
        .map(|s| (s.id.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert_eq!(skipped[0].0, "mine");
    assert!(skipped[0].1.starts_with("it has no tag"), "{skipped:?}");
    assert_eq!(skipped[1].0, "theirs");
    assert!(
        skipped[1]
            .1
            .starts_with("no index lists https://example.com/theirs"),
        "{skipped:?}"
    );
    assert!(report.written.is_empty());
    assert_eq!(world.files(), before);
    // Naming only an entry without a tag needs no index.
    let report = world.update(&["mine"], None).unwrap();
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.notes[0].starts_with("nothing to update"),
        "{:?}",
        report.notes
    );
    // --tag names the release of one vendor.
    let options = UpdateOptions {
        ids: vec!["lunar".to_string(), "theirs".to_string()],
        tag: Some("v1".to_string()),
        allow_yanked: false,
    };
    let err = world.update_options(&options, None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert!(format!("{err:#}").contains("--tag names the release of one vendor"));
    // A vendor that lunar.toml does not list.
    let err = world.update(&["nothing"], None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert_eq!(error_report(&err).next, ["lunar vendor add nothing"]);
    assert_eq!(world.files(), before);
}

#[test]
fn an_update_edit_refused_stops_before_the_fetch() {
    let (world, _, _) = world_with_a_new_requirement("up-edit");
    let before = world.files();
    let err = with_fault(Fault::Edit, || world.update(&["lunar-plugins"], None)).unwrap_err();
    assert_eq!(code(&err), "config.edit_refused", "{err:#}");
    assert_eq!(error_report(&err).next, ["lunar vendor update"]);
    let text = format!("{err:#}");
    assert!(text.contains("nothing was fetched"), "{text}");
    assert!(text.contains("    tag = \"v2\",\n"), "{text}");
    assert_eq!(world.files(), before);
    // Nothing was fetched: no clone of tools, no tag v2.
    assert!(!world.base.join("tools").exists());
    let clone = world.base.join("lunar-plugins");
    assert!(
        std::process::Command::new("git")
            .args([
                "-C",
                clone.to_str().unwrap(),
                "rev-parse",
                "-q",
                "--verify",
                "refs/tags/v2"
            ])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );
}

#[test]
fn lunar_and_a_required_vendor_are_not_removed() {
    let mut world = World::new("rm-required");
    // A member of lunar requires tools.
    world.lunar("tools");
    world.plugins("tools", TOOLS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world.add(&["lunar"], None).unwrap();
    let before = world.files();
    let err = world.remove("lunar", None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    let err = world.remove("tools", None).unwrap_err();
    assert_eq!(code(&err), "vendor.dependency_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains(
            "vendor tools cannot be removed: vendor lunar-oem (of the repository of lunar) requires it"
        ),
        "{err:#}"
    );
    let err = world.remove("nothing", None).unwrap_err();
    assert_eq!(code(&err), "cli.argument_invalid", "{err:#}");
    assert_eq!(world.files(), before);
}

#[test]
fn removing_a_vendor_drops_its_rows_only() {
    let mut world = World::new("rm-rows");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.plugins("tools", TOOLS_URL, "lunar", true);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world
        .add(&["lunar", "lunar-plugins", "tools"], None)
        .unwrap();
    let previous = Lock::load(&world.root).unwrap();
    let trust = world.text("trust.toml");
    let report = world.remove("lunar-plugins", None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    assert!(report.unrequired.is_empty());
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("and the trust.toml entry of https://github.com/lunar-example/lunar-plugins stay as they are")),
        "{:?}",
        report.notes
    );
    // The other rows are as they were, `scope` aside.
    let mut expected = previous.clone();
    expected.retain_vendors(|id| id != "lunar-plugins");
    let unscoped = |lock: &Lock| {
        let mut lock = lock.clone();
        for plugin in &mut lock.plugins {
            plugin.scope.clear();
        }
        lock.to_toml().unwrap()
    };
    let now = Lock::load(&world.root).unwrap();
    assert_eq!(unscoped(&now), unscoped(&expected));
    assert!(now.plugin("lunar-plugins-probe").is_none());
    assert!(now.plugin("tools-probe").is_some());
    let toml = world.text("lunar.toml").unwrap();
    assert!(!toml.contains("id = \"lunar-plugins\""), "{toml}");
    assert_eq!(world.text("trust.toml"), trust);
    assert!(world.base.join("lunar-plugins/.git").is_dir());
    world.lock_unchanged();
}

#[test]
fn a_removal_that_fails_before_lunar_toml_prints_the_change_to_write() {
    for (name, removed) in [
        ("rm-fault-plain", "lunar-plugins"),
        ("rm-fault-dep", "extras"),
    ] {
        let mut world = World::new(name);
        world.lunar("");
        world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
        world.plugins("tools", TOOLS_URL, "lunar", false);
        let extras = "https://github.com/lunar-example/extras";
        world.requiring("extras", extras, "tools");
        for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL, extras] {
            world.trust(url);
        }
        world
            .add(&["lunar", "lunar-plugins", "extras"], None)
            .unwrap();
        assert!(Lock::load(&world.root).unwrap().vendor("tools").is_some());
        let toml = world.text("lunar.toml").unwrap();
        let err = with_fault(Fault::BeforeToml, || world.remove(removed, None)).unwrap_err();
        assert_eq!(code(&err), "vendor.incomplete", "{err:#}");
        assert_eq!(error_report(&err).next, ["lunar vendor show"]);
        let text = format!("{err:#}");
        assert!(
            text.contains("lunar.lock written; lunar.toml not written"),
            "{text}"
        );
        assert_eq!(world.text("lunar.toml").unwrap(), toml);
        let block = entry_block(
            &text,
            &format!(
                "remove the entry of vendor {removed} from the vendor list of lunar.toml:\n\n"
            ),
        );
        assert!(toml.contains(&block), "{block}\n{toml}");
        fs::write(world.root.join("lunar.toml"), toml.replacen(&block, "", 1)).unwrap();
        world.lock_unchanged();
        drop(world);
    }
    // Without the fault: what extras required stays, with a hint.
    let mut world = World::new("rm-unrequired");
    world.lunar("");
    world.plugins("tools", TOOLS_URL, "lunar", false);
    let extras = "https://github.com/lunar-example/extras";
    world.requiring("extras", extras, "tools");
    for url in [LUNAR_URL, TOOLS_URL, extras] {
        world.trust(url);
    }
    world.add(&["lunar", "extras"], None).unwrap();
    let report = world.remove("extras", None).unwrap();
    assert_eq!(report.unrequired, ["tools"]);
    assert!(
        report.notes[0].contains(
            "nothing requires it any more now that extras is gone: lunar vendor remove tools"
        ),
        "{:?}",
        report.notes
    );
    assert!(world.text("lunar.toml").unwrap().contains("id = \"tools\""));
    world.lock_unchanged();
}

#[test]
fn a_removal_that_would_drop_a_comment_writes_nothing() {
    let mut world = World::new("rm-comment");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let toml = world.text("lunar.toml").unwrap();
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(
            "    id = \"lunar-plugins\",\n",
            "    id = \"lunar-plugins\",\n    # Pinned for the release.\n",
        ),
    )
    .unwrap();
    let before = world.files();
    let err = world.remove("lunar-plugins", None).unwrap_err();
    assert_eq!(code(&err), "config.edit_refused", "{err:#}");
    assert_eq!(
        error_report(&err).next,
        ["lunar vendor remove lunar-plugins"]
    );
    let text = format!("{err:#}");
    assert!(text.contains("drop a comment"), "{text}");
    assert!(
        text.contains(
            "remove the entry of vendor lunar-plugins from the vendor list of lunar.toml"
        ),
        "{text}"
    );
    assert_eq!(world.files(), before);
}

impl World {
    /// `lunar vendor lock` without an index cache.
    fn lock_without_cache(&self) -> anyhow::Result<()> {
        let project = Project::load(&self.root).unwrap();
        crate::build::vendor_index::with_cache(&self.base.join("no-cache"), || {
            vendor::lock_with(&project, &self.home, None, &self.index.remotes)
        })
        .map(drop)
    }

    /// lunar.toml without the entry of `id`.
    fn toml_without(&self, id: &str) -> String {
        let toml = self.text("lunar.toml").unwrap();
        let start = toml
            .find(&format!("  {{\n    id = \"{id}\""))
            .unwrap_or_else(|| panic!("{toml}"));
        let end = start + toml[start..].find("  },\n").unwrap() + "  },\n".len();
        format!("{}{}", &toml[..start], &toml[end..])
    }
}

#[test]
fn an_updated_vendor_takes_the_indexed_commit_over_its_old_row() {
    let mut world = World::new("up-old-row");
    world.lunar("");
    let (_, indexed) = world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.plugins("tools", TOOLS_URL, "lunar", false);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    // The local tag v1 is a commit of the user's, locked while no index
    // in the cache listed the vendor.
    let clone = world.base.join("lunar-plugins");
    write(
        &clone,
        "p/lunar-plugins-probe/run.sh",
        "#!/bin/sh\necho mine\n",
    );
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "mine"]);
    git(&clone, &["tag", "-f", "v1"]);
    let mine = head(&clone);
    let toml = world.text("lunar.toml").unwrap();
    fs::write(
        world.root.join("lunar.toml"),
        world.toml_without("lunar-plugins"),
    )
    .unwrap();
    world.lock_without_cache().unwrap();
    fs::write(world.root.join("lunar.toml"), &toml).unwrap();
    world.lock_without_cache().unwrap();
    let row = |world: &World| {
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar-plugins")
            .unwrap()
            .commit
            .clone()
    };
    assert_eq!(row(&world), mine);
    // The update finds the local tag elsewhere; once it is deleted, the
    // release that the index checked is imported and locked.
    let err = world.update(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    git(&clone, &["tag", "-d", "v1"]);
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(
        report.updated[0].previous_commit.as_deref(),
        Some(mine.as_str())
    );
    // The move of the tag is said, as `lunar vendor lock` would refuse it.
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("tag v1 was moved") && n.contains(&mine)),
        "{:?}",
        report.notes
    );
    assert_eq!(row(&world), indexed);
    // A vendor that the command does not change keeps its locked commit,
    // which is not checked against the indexes again: lunar's index row
    // now pins v1 elsewhere, and tools is added all the same.
    let lunar = Lock::load(&world.root).unwrap().vendor("lunar").cloned();
    world.publish("lunar", LUNAR_URL, vec![row_at("v1", &"ab".repeat(20))]);
    let report =
        crate::build::vendor_index::with_cache(&world.cache_dir(), || world.add(&["tools"], None))
            .unwrap();
    assert_eq!(report.vendors[0].id, "tools");
    assert_eq!(
        Lock::load(&world.root).unwrap().vendor("lunar").cloned(),
        lunar
    );
}

/// A row of lunar's release `tag` at `commit`, with its member.
fn row_at(tag: &str, commit: &str) -> DerivedRelease {
    let mut lunar = row(tag, commit, Kind::Features);
    lunar.members = vec![DerivedMember {
        id: "lunar-oem".to_string(),
        namespace: "oems/oem".to_string(),
        requires: Vec::new(),
    }];
    lunar
}

#[test]
fn a_partial_lock_keeps_the_rows_of_a_vendor_taken_out_by_hand() {
    let mut world = World::new("up-by-hand");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.plugins("tools", TOOLS_URL, "lunar", false);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    fs::write(
        world.root.join("lunar.toml"),
        world.toml_without("lunar-plugins"),
    )
    .unwrap();
    let before = world.files();
    let err = world.add(&["tools"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("out of date for lunar-plugins"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    let lock = Lock::load(&world.root).unwrap();
    assert!(lock.vendor("lunar-plugins").is_some());
    assert!(lock.plugin("lunar-plugins-probe").is_some());
}

#[test]
fn a_moved_tag_is_found_whatever_way_the_url_is_written() {
    let mut world = World::new("up-url-form");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    let toml = world.text("lunar.toml").unwrap();
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace(
            &format!("url = \"{PLUGINS_URL}\""),
            &format!("url = \"{PLUGINS_URL}.git\""),
        ),
    )
    .unwrap();
    let clone = world.base.join("lunar-plugins");
    write(
        &clone,
        "p/lunar-plugins-probe/run.sh",
        "#!/bin/sh\necho moved\n",
    );
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "moved"]);
    git(&clone, &["tag", "-f", "v1"]);
    let before = world.text("lunar.lock");
    let err = world.lock_without_cache().unwrap_err();
    assert_eq!(code(&err), "vendor.tag_moved", "{err:#}");
    assert_eq!(world.text("lunar.lock"), before);
}

#[test]
fn a_listed_vendor_without_its_row_needs_vendor_lock_before_its_requires_are_read() {
    let mut world = World::new("up-no-row");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.plugins("tools", TOOLS_URL, "lunar", false);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    // lunar.lock is gone: lunar, which tools requires, has no row.
    fs::remove_file(world.root.join("lunar.lock")).unwrap();
    let before = world.files();
    let err = world.add(&["tools"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("out of date for lunar, lunar-plugins"),
        "{err:#}"
    );
    let err = world.update(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains("out of date for lunar:"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
}

#[test]
fn a_vendor_whose_clone_is_gone_is_removed_with_a_note() {
    let mut world = World::new("rm-no-clone");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    remove_tree(&world.base.join("lunar-plugins")).unwrap();
    let report = world.remove("lunar-plugins", None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.starts_with("the requires of vendor lunar-plugins could not be read")),
        "{:?}",
        report.notes
    );
    assert!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar-plugins")
            .is_none()
    );
}

#[test]
fn an_index_row_adds_no_vendor_that_the_release_does_not_require() {
    let mut world = World::new("up-extra");
    world.lunar("");
    world.plugins("tools", TOOLS_URL, "lunar", false);
    // The release requires lunar only; its index row adds tools.
    let (_, commit) = world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    let mut release = row("v1", &commit, Kind::Plugins);
    release.requires = vec![VendorDep::Hard("lunar".to_string()), plugins_dep("tools")];
    release.plugins = vec![derived_plugin("lunar-plugins-probe", EntryKind::Exec)];
    world.publish("lunar-plugins", PLUGINS_URL, vec![release]);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL] {
        world.trust(url);
    }
    world.add(&["lunar"], None).unwrap();
    let before = world.files();
    let err = world.add(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    let text = format!("{err:#}");
    assert!(
        text.contains("index lunar lists lunar-plugins@v1 as requiring vendor tools"),
        "{text}"
    );
    assert_eq!(world.files(), before);
    assert!(!world.text("lunar.toml").unwrap().contains("id = \"tools\""));
    // Checked before anything touches the disk: no clone of tools.
    assert!(!world.base.join("tools").exists());
    assert!(text.contains("are as they were"), "{text}");
}

/// `lunar vendor update` to a release whose index row adds a vendor
/// that its real vendor.toml does not require, or requires only as
/// optional, is refused before any clone is created.
#[test]
fn an_update_takes_no_vendor_that_the_new_release_does_not_hard_require() {
    for (name, requires) in [
        ("up-extra-new", "requires = [\"lunar\"]"),
        (
            "up-extra-optional",
            "requires = [\"lunar\", { id = \"tools\", features = false, optional = true }]",
        ),
    ] {
        let (world, _, _) = world_with_v2(name, requires);
        let before = world.files();
        let err = world.update(&["lunar-plugins"], None).unwrap_err();
        assert_eq!(code(&err), "vendor.index_mismatch", "{name}: {err:#}");
        let text = format!("{err:#}");
        assert!(
            text.contains("index lunar lists lunar-plugins@v2 as requiring vendor tools"),
            "{name}: {text}"
        );
        assert_eq!(world.files(), before, "{name}");
        assert!(!world.base.join("tools").exists(), "{name}");
    }
}

#[test]
fn an_update_without_a_tag_that_moves_back_says_so() {
    let mut world = World::new("up-back");
    world.lunar("");
    let (work, v1) = world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    let v2 = world.release(&work, &[("more.txt", "more\n".to_string())], "v2");
    let release = |tag: &str, commit: &str, lunar: &str| {
        let mut release = row(tag, commit, Kind::Plugins);
        release.requires = vec![VendorDep::Hard("lunar".to_string())];
        release.plugins = vec![derived_plugin("lunar-plugins-probe", EntryKind::Exec)];
        release.lunar = Some(lunar.to_string());
        release
    };
    world.publish(
        "lunar-plugins",
        PLUGINS_URL,
        vec![release("v1", &v1, "0.1"), release("v2", &v2, "0.1")],
    );
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar", "lunar-plugins"], None).unwrap();
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar-plugins")
            .unwrap()
            .commit,
        v2
    );
    // v2 now needs a newer lunar: the latest release this lunar uses is v1.
    world.publish(
        "lunar-plugins",
        PLUGINS_URL,
        vec![release("v1", &v1, "0.1"), release("v2", &v2, "99.0")],
    );
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.updated[0].tag, "v1");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.starts_with("vendor lunar-plugins moves back from v2 to v1")),
        "{:?}",
        report.notes
    );
}

const QCOM_URL: &str = "https://github.com/lunar-example/qcom";

/// Lists the source repository vendor `qcom` (an entry with `ref`) in
/// lunar.toml and locks it for android14-6.1 with one group, as `lunar
/// vendor lock` would have.
fn with_branch_vendor(world: &World) {
    world.trust(QCOM_URL);
    let toml = world.text("lunar.toml").unwrap();
    let end = toml.find("\n]\n").unwrap() + 1;
    let entry = format!(
        "  {{\n    id = \"qcom\",\n    local = \"../qcom\",\n    ref = \"refs/heads/lunar/{{branch}}\",\n    url = \"{QCOM_URL}\",\n  }},\n"
    );
    fs::write(
        world.root.join("lunar.toml"),
        format!("{}{entry}{}", &toml[..end], &toml[end..]),
    )
    .unwrap();
    let commit = "ab".repeat(20);
    let mut lock = Lock::load(&world.root).unwrap();
    lock.set_vendor(crate::config::lock::LockedVendor {
        id: "qcom".to_string(),
        url: QCOM_URL.to_string(),
        commit: commit.clone(),
        from: "project".to_string(),
        branch: Some("android14-6.1".to_string()),
        reference: Some("refs/heads/lunar/android14-6.1".to_string()),
        tag: None,
    });
    lock.groups.push(crate::config::lock::LockedGroup {
        id: "groups/qcom/display".to_string(),
        branch: "android14-6.1".to_string(),
        builder: crate::config::module_groups::BuiltBy::Scripts,
        commit,
        from: "vendor:qcom".to_string(),
        path: "display".to_string(),
    });
    lock.save_with(&world.root, None).unwrap();
    assert_eq!(branch_rows(world).len(), 2);
}

/// The text of the rows of lunar.lock that lock `qcom`, its groups
/// included.
fn branch_rows(world: &World) -> Vec<String> {
    world
        .text("lunar.lock")
        .unwrap()
        .split("\n  {\n")
        .filter(|row| row.contains("\"qcom\"") || row.contains("\"vendor:qcom\""))
        .map(|row| row[..row.find("\n  },").unwrap_or(row.len())].to_string())
        .collect()
}

/// Changes the `ref` of `qcom` in lunar.toml after the lock.
fn with_another_ref(world: &World) {
    let toml = world.text("lunar.toml").unwrap();
    assert!(toml.contains("refs/heads/lunar/{branch}"), "{toml}");
    fs::write(
        world.root.join("lunar.toml"),
        toml.replace("refs/heads/lunar/{branch}", "refs/heads/other/{branch}"),
    )
    .unwrap();
}

#[test]
fn the_rows_of_a_source_repository_vendor_stay_as_they_were_locked() {
    // add.
    let mut world = World::new("branch-add");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    with_branch_vendor(&world);
    let rows = branch_rows(&world);
    world.add(&["lunar-plugins"], None).unwrap();
    assert_eq!(branch_rows(&world), rows);
    drop(world);
    // update, then remove.
    let (world, v2, _) = world_with_a_new_requirement("branch-update");
    with_branch_vendor(&world);
    let rows = branch_rows(&world);
    let report = world.update(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.updated[0].commit, v2);
    assert_eq!(branch_rows(&world), rows);
    world.remove("lunar-plugins", None).unwrap();
    assert_eq!(branch_rows(&world), rows);
    let text = world.text("lunar.toml").unwrap();
    assert!(text.contains("id = \"qcom\""), "{text}");
}

#[test]
fn a_ref_changed_since_the_lock_needs_vendor_lock_first() {
    // add.
    let mut world = World::new("ref-add");
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(PLUGINS_URL);
    world.add(&["lunar"], None).unwrap();
    with_branch_vendor(&world);
    with_another_ref(&world);
    let before = world.files();
    let err = world.add(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(format!("{err:#}").contains("qcom"), "{err:#}");
    assert_eq!(world.files(), before);
    drop(world);
    // update and remove.
    let (world, _, _) = world_with_a_new_requirement("ref-update");
    with_branch_vendor(&world);
    with_another_ref(&world);
    let before = world.files();
    let err = world.update(&["lunar-plugins"], None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(format!("{err:#}").contains("qcom"), "{err:#}");
    assert_eq!(world.files(), before);
    let err = world.remove("lunar-plugins", None).unwrap_err();
    assert_eq!(code(&err), "vendor.lock_mismatch", "{err:#}");
    assert!(format!("{err:#}").contains("qcom"), "{err:#}");
    assert_eq!(world.files(), before);
}

#[test]
fn a_partial_lock_keeps_the_row_of_a_vendor_without_a_tag_whose_main_moved() {
    let mut world = World::new("untagged-ahead");
    let row = super::untagged_lunar_ahead(&mut world);
    let report = world.add(&["lunar-plugins"], None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    let lock = Lock::load(&world.root).unwrap();
    // lunar stays at its locked commit, not at the main it moved to.
    assert_eq!(lock.vendor("lunar").cloned(), Some(row));
    assert!(lock.vendor("lunar-plugins").is_some());
}

#[test]
fn a_scope_that_grows_for_a_vendor_left_alone_is_confirmed() {
    let mut world = World::new("scope-grows");
    let (lunar_work, v1) = world.lunar("");
    // tools: a vendor without features whose plugin has a hook.
    let plugin = "tools-hook";
    let tools_work = world.repo(
        TOOLS_URL,
        &[
            (
                "vendor.toml",
                plugins_vendor_toml("tools", "requires = [\"lunar\"]\n", &format!("p/{plugin}")),
            ),
            (
                &format!("p/{plugin}/plugin.toml"),
                format!(
                    "name = \"{plugin}\"\nschema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
                ),
            ),
            (&format!("p/{plugin}/run.sh"), "#!/bin/sh\n".to_string()),
        ],
    );
    let tools = world.tag(&tools_work, "v1");
    let mut release = row("v1", &tools, Kind::Plugins);
    release.requires = vec![VendorDep::Hard("lunar".to_string())];
    release.plugins = vec![DerivedPlugin {
        hooks: vec![crate::plugin::api::Stage::Plan],
        ..derived_plugin(plugin, EntryKind::Exec)
    }];
    world.publish("tools", TOOLS_URL, vec![release]);
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world.add(&["lunar", "tools"], None).unwrap();
    let scope = |world: &World| {
        Lock::load(&world.root)
            .unwrap()
            .plugin(plugin)
            .unwrap()
            .scope
            .clone()
    };
    let narrow = scope(&world);
    assert!(!narrow.contains(&"lunar-oem".to_string()), "{narrow:?}");
    // lunar v2: its member lunar-oem requires tools, whose hook then acts
    // on it too. tools itself is left alone.
    let member = fs::read_to_string(lunar_work.join("oems/oem/vendor.toml")).unwrap();
    let v2 = world.release(
        &lunar_work,
        &[(
            "oems/oem/vendor.toml",
            member.replace(
                "branches = [\"*\"]\n",
                "branches = [\"*\"]\nrequires = [{ id = \"tools\", features = false }]\n",
            ),
        )],
        "v2",
    );
    let members = |requires: Vec<VendorDep>| {
        vec![DerivedMember {
            id: "lunar-oem".to_string(),
            namespace: "oems/oem".to_string(),
            requires,
        }]
    };
    let mut old = row("v1", &v1, Kind::Features);
    old.members = members(Vec::new());
    let mut new = row("v2", &v2, Kind::Features);
    new.members = members(vec![plugins_dep("tools")]);
    world.publish("lunar", LUNAR_URL, vec![old, new]);
    // Without a terminal: refused, nothing written.
    let before = world.files();
    let err = world.update(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!("plugin {plugin}: the plugin would now act on")),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    // Confirmed: the wider scope is recorded.
    let yes = Answer::new(true);
    world.update(&["lunar"], Some(&yes)).unwrap();
    assert!(yes.shown.lock().unwrap().contains(plugin));
    let wide = scope(&world);
    assert!(wide.contains(&"lunar-oem".to_string()), "{wide:?}");
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("tools")
            .unwrap()
            .commit,
        tools
    );
}

#[test]
fn a_vendor_that_is_only_optionally_required_is_removed() {
    let mut world = World::new("rm-optional");
    let (lunar_work, v1) = world.lunar("");
    world.plugins("tools", TOOLS_URL, "lunar", false);
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    // lunar v2: its member lunar-oem may use tools, but does not need it.
    let member = fs::read_to_string(lunar_work.join("oems/oem/vendor.toml")).unwrap();
    let v2 = world.release(
        &lunar_work,
        &[(
            "oems/oem/vendor.toml",
            member.replace(
                "branches = [\"*\"]\n",
                "branches = [\"*\"]\nrequires = [{ id = \"tools\", features = false, optional = true }]\n",
            ),
        )],
        "v2",
    );
    let optional: VendorDep =
        toml::from_str::<toml::Table>("d = { id = \"tools\", features = false, optional = true }")
            .unwrap()["d"]
            .clone()
            .try_into()
            .unwrap();
    let member_row = |requires: Vec<VendorDep>| {
        vec![DerivedMember {
            id: "lunar-oem".to_string(),
            namespace: "oems/oem".to_string(),
            requires,
        }]
    };
    let mut old = row("v1", &v1, Kind::Features);
    old.members = member_row(Vec::new());
    let mut new = row("v2", &v2, Kind::Features);
    new.members = member_row(vec![optional]);
    world.publish("lunar", LUNAR_URL, vec![old, new]);
    world.add(&["lunar", "tools"], None).unwrap();
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar")
            .unwrap()
            .commit,
        v2
    );
    let report = world.remove("tools", None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    let toml = world.text("lunar.toml").unwrap();
    assert!(!toml.contains("id = \"tools\""), "{toml}");
    assert!(Lock::load(&world.root).unwrap().vendor("tools").is_none());
}

/// A project that lists lunar and acme, added from the index after a
/// yes; acme's clone in the index world and its commit.
fn with_acme_added(name: &str) -> (World, PathBuf, String) {
    let (world, work, acme) = World::with_lunar_and_acme(name);
    world.add(&["acme"], Some(&Answer::new(true))).unwrap();
    (world, work, acme)
}

/// `vendor update` moves a repository with features to its next release:
/// only its row changes.
#[test]
fn a_repository_with_features_is_updated_to_its_next_release() {
    let (world, work, v1) = with_acme_added("up-acme");
    let v2 = world.release(&work, &[("acme/d/more.c", "x\n".to_string())], "v2");
    world.publish(
        "acme",
        ACME_FEATURES_URL,
        vec![acme_row("v1", &v1, "acme"), acme_row("v2", &v2, "acme")],
    );
    let previous = Lock::load(&world.root).unwrap();
    world.update(&["acme"], None).unwrap();
    let now = Lock::load(&world.root).unwrap();
    let row = now.vendor("acme").unwrap();
    assert_eq!(
        (row.commit.as_str(), row.tag.as_deref()),
        (v2.as_str(), Some("v2"))
    );
    let mut expected = previous.clone();
    for vendor in &mut expected.vendors {
        if vendor.id == "acme" {
            *vendor = row.clone();
        }
    }
    assert_eq!(now, expected);
    let toml = world.text("lunar.toml").unwrap();
    assert!(
        toml.contains("    id = \"acme\",\n    local = \"../acme\",\n    tag = \"v2\",\n"),
        "{toml}"
    );
    world.lock_unchanged();
}

/// `vendor remove` takes out a repository with features that nothing
/// requires, but not one whose member another repository with features
/// hard-requires: the composition refuses it, and nothing is written.
#[test]
fn a_repository_with_features_is_removed_unless_another_requires_a_member() {
    let (world, _, _) = with_acme_added("rm-acme");
    let report = world.remove("acme", None).unwrap();
    assert_eq!(report.written, ["lunar.lock", "lunar.toml"]);
    assert!(Lock::load(&world.root).unwrap().vendor("acme").is_none());
    assert!(!world.text("lunar.toml").unwrap().contains("id = \"acme\""));
    world.lock_unchanged();
    drop(world);

    // bravo, a repository with features, requires the member acme-sub.
    let (mut world, _, _) = with_acme_added("rm-acme-required");
    const BRAVO_URL: &str = "https://github.com/acme-example/bravo";
    let work = world.repo(
        BRAVO_URL,
        &[
            (
                "vendor.toml",
                "schema = 1\nid = \"bravo\"\nname = \"B\"\nnamespace = \"bravo\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"acme-sub\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n".to_string(),
            ),
            ("bravo/d/manifest.toml", FEATURE.to_string()),
        ],
    );
    let commit = world.tag(&work, "v1");
    let mut bravo = row("v1", &commit, Kind::Features);
    bravo.namespace = Some("bravo".to_string());
    bravo.requires = vec![VendorDep::Hard("acme-sub".to_string())];
    world.publish("bravo", BRAVO_URL, vec![bravo]);
    world.add(&["bravo"], Some(&Answer::new(true))).unwrap();
    let before = world.files();
    let err = world.remove("acme", Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "vendor.dependency_invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("names vendor acme-sub, which is not loaded"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
}

/// Trusts `url` with features, as `lunar trust add <url> --features`.
fn trust_features(world: &World, url: &str) {
    let mut trust = Trust::load(&world.root).unwrap();
    let normalized = crate::config::trust::normalize(url).unwrap();
    trust.add(&normalized, Some(PluginLevel::Sandbox));
    trust.add_features(&normalized);
    trust.save(&world.root).unwrap();
}

/// lunar.lock with the URL `from` of a row replaced by `to`, as when
/// lunar.toml's URL was edited by hand after the lock.
fn locked_from(world: &World, from: &str, to: &str) {
    let text = world.text("lunar.lock").unwrap();
    assert!(text.contains(from), "{text}");
    fs::write(world.root.join("lunar.lock"), text.replace(from, to)).unwrap();
}

/// The requires read at a locked commit are those of the URL that
/// lunar.lock locked it from: trust.toml needs `features = true` for
/// that URL, not for the one lunar.toml has now. For the repository that
/// `vendor remove` takes out, a refusal is a note.
#[test]
fn a_locked_commit_is_read_only_with_features_for_its_locked_url() {
    const OLD_ACME: &str = "https://github.com/old-example/acme";
    let (world, _, _) = with_acme_added("rm-old-url");
    locked_from(&world, ACME_FEATURES_URL, OLD_ACME);
    let report = world.remove("acme", None).unwrap();
    assert!(
        report.notes.iter().any(|note| note
            .starts_with("the requires of vendor acme could not be read")
            && note.contains("github.com/old-example/acme puts code into the kernel build")),
        "{:?}",
        report.notes
    );
}

const OLD_URL: &str = "https://github.com/old-example/vendor";

/// `vendor update lunar --tag` after a hand edit of lunar's URL: the old
/// commit, locked from the URL that the project leaves, is not read, so
/// that URL needs no `features = true` and never gets it.
#[test]
fn moving_lunar_needs_no_flag_for_the_url_it_leaves() {
    let mut world = World::new("up-old-url");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    locked_from(&world, LUNAR_URL, OLD_URL);
    let yes = Answer::new(true);
    world
        .update_options(
            &UpdateOptions {
                ids: vec!["lunar".to_string()],
                tag: Some("v1".to_string()),
                ..UpdateOptions::default()
            },
            Some(&yes),
        )
        .unwrap();
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().url, LUNAR_URL);
    let trust = world.text("trust.toml").unwrap();
    assert!(!trust.contains("old-example"), "{trust}");
    // The move itself is shown for the confirmation.
    let shown = yes.shown.lock().unwrap().clone();
    assert!(
        shown.contains("url was https://github.com/old-example/vendor"),
        "{shown}"
    );
}

/// The old commit of lunar locked from another URL than lunar.toml has
/// is left out of the old scope map of the candidate lock: nothing of it
/// is read there either.
#[test]
fn the_old_commit_of_lunar_from_another_url_is_left_out_of_the_old_scopes() {
    let mut world = World::new("up-old-owners");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let project = Project::load(&world.root).unwrap();
    let tmp = world.home.tmp_dir().unwrap();
    let moving: std::collections::BTreeMap<String, String> =
        [("lunar".to_string(), String::new())].into();
    let unread = |lock: &Lock| {
        let kinds = crate::build::vendor_graph::kinds(&project, &tmp, lock);
        let old = crate::build::vendor_change::old_lunar(&project, lock, &tmp, &moving);
        crate::build::vendor_change::unread(&kinds, &moving, old)
    };
    // From the URL that lunar.toml has: read, with the flag checked,
    // when lunar.lock has a scope to judge; not read without one.
    let mut lock = Lock::load(&world.root).unwrap();
    assert_eq!(unread(&lock), ["lunar".to_string()].into());
    with_a_scope(&mut lock);
    assert!(unread(&lock).is_empty());
    locked_from(&world, LUNAR_URL, OLD_URL);
    let mut lock = Lock::load(&world.root).unwrap();
    with_a_scope(&mut lock);
    let unread = unread(&lock);
    assert_eq!(unread, ["lunar".to_string()].into());
    let all = crate::build::vendor_graph::owners_at(&project, &tmp, &lock);
    assert_eq!(all.urls.get("lunar-oem").map(String::as_str), Some(OLD_URL));
    let left = crate::build::vendor_graph::owners_except(&project, &tmp, &lock, &unread);
    assert!(left.urls.is_empty(), "{left:?}");
    assert!(left.read_at(&lock));
}

/// `lock` with a plugin row that has a `scope`, so that the candidate
/// lock would judge an old scope.
fn with_a_scope(lock: &mut Lock) {
    lock.plugins.push(crate::config::lock::LockedPlugin {
        name: "tools-hook".to_string(),
        from: "vendor:tools".to_string(),
        path: "p/tools-hook".to_string(),
        commit: "0".repeat(40),
        permission: Permission::Sandbox,
        scope: vec!["lunar-oem".to_string()],
        hooks: Vec::new(),
        gates: None,
        inspect: None,
    });
}

/// A world with lunar, whose member lunar-oem requires the vendor
/// without features tools, and tools, whose plugin tools-hook has a hook
/// and so acts on lunar-oem: lunar.lock records that scope. The work
/// tree of lunar and its v1.
fn scoped_world(name: &str) -> (World, PathBuf, String) {
    let mut world = World::new(name);
    let (work, v1) = world.lunar("tools");
    let plugin = "tools-hook";
    world.hook_tools();
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world
        .add(&["lunar", "tools"], Some(&Answer::new(true)))
        .unwrap();
    let lock = Lock::load(&world.root).unwrap();
    let scope = &lock.plugin(plugin).unwrap().scope;
    assert!(scope.contains(&"lunar-oem".to_string()), "{scope:?}");
    (world, work, v1)
}

/// A row of lunar's release `tag` at `commit` in [`scoped_world`].
fn scoped_row(tag: &str, commit: &str) -> DerivedRelease {
    let mut lunar = row_at(tag, commit);
    lunar.members[0].requires = vec![plugins_dep("tools")];
    lunar
}

impl World {
    /// tools: a vendor without features that requires lunar, with the
    /// plugin tools-hook that has a hook, released as v1 and listed in
    /// the index; its work tree and commit.
    fn hook_tools(&mut self) -> (PathBuf, String) {
        let work = self.repo(
            TOOLS_URL,
            &[
                (
                    "vendor.toml",
                    plugins_vendor_toml("tools", "requires = [\"lunar\"]\n", "p/tools-hook"),
                ),
                (
                    "p/tools-hook/plugin.toml",
                    "name = \"tools-hook\"\nschema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n".to_string(),
                ),
                ("p/tools-hook/run.sh", "#!/bin/sh\n".to_string()),
            ],
        );
        let commit = self.tag(&work, "v1");
        self.publish(
            "tools",
            TOOLS_URL,
            vec![hook_tools_row("v1", &commit, &["lunar"])],
        );
        (work, commit)
    }
}

/// `vendor add acme` after acme's entry was taken out of lunar.toml by
/// hand, its row at an older commit left in lunar.lock: nothing checked
/// that row's commit, so the candidate lock does not read it for the old
/// scope map, and the old scope that names acme-sub approves nothing.
#[test]
fn a_leftover_row_of_an_added_vendor_approves_no_old_scope() {
    let mut world = World::new("add-leftover");
    world.lunar("");
    world.hook_tools();
    let files: Vec<(String, String)> = acme_files("acme")
        .into_iter()
        .map(|(path, text)| {
            let text = text.replace(
                "id = \"acme-sub\"\nname = \"S\"\nnamespace = \"acme/sub\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]",
                "id = \"acme-sub\"\nname = \"S\"\nnamespace = \"acme/sub\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\", { id = \"tools\", features = false }]",
            );
            (path, text)
        })
        .collect();
    assert!(files[1].1.contains("\"tools\""), "{files:?}");
    let files: Vec<(&str, String)> = files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    let work = world.repo(ACME_FEATURES_URL, &files);
    let v1 = world.tag(&work, "v1");
    let release = |tag: &str, commit: &str| {
        let mut release = acme_row(tag, commit, "acme");
        release.members[0].requires.push(plugins_dep("tools"));
        release
    };
    world.publish("acme", ACME_FEATURES_URL, vec![release("v1", &v1)]);
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    trust_features(&world, ACME_FEATURES_URL);
    let yes = Answer::new(true);
    world.add(&["lunar", "tools"], Some(&yes)).unwrap();
    world.add(&["acme"], Some(&yes)).unwrap();
    let scope = |world: &World| {
        Lock::load(&world.root)
            .unwrap()
            .plugin("tools-hook")
            .unwrap()
            .scope
            .clone()
    };
    assert!(scope(&world).contains(&"acme-sub".to_string()));
    // acme v2, added back after its entry was taken out: the lock changes,
    // and its old row at v1 is left over.
    let v2 = world.release(&work, &[("acme/d/more.c", "x\n".to_string())], "v2");
    world.publish(
        "acme",
        ACME_FEATURES_URL,
        vec![release("v1", &v1), release("v2", &v2)],
    );
    fs::write(world.root.join("lunar.toml"), world.toml_without("acme")).unwrap();
    assert!(Lock::load(&world.root).unwrap().vendor("acme").is_some());
    let before = world.files();
    let err = world.add(&["acme"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains("plugin tools-hook: the plugin would now act on"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    world.add(&["acme"], Some(&yes)).unwrap();
    assert!(yes.shown.lock().unwrap().contains("now acts on acme-sub"));
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("acme").unwrap().commit, v2);
    assert!(scope(&world).contains(&"acme-sub".to_string()));
}

/// Whether lunar's old commit is read is decided once, before the
/// fetch: a clone that is missing then leaves the commit unread, so no
/// flag is asked for it, and it stays out of the old scope map though
/// the clone is back by the time that map is built.
#[test]
fn whether_the_old_commit_of_lunar_is_read_is_decided_once() {
    use crate::build::vendor_change::{OldLunar, loaded_lunar, old_lunar, unread};
    let mut world = World::new("up-old-once");
    world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    without_features(&world);
    let project = Project::load(&world.root).unwrap();
    let tmp = world.home.tmp_dir().unwrap();
    let mut lock = Lock::load(&world.root).unwrap();
    with_a_scope(&mut lock);
    let moving: std::collections::BTreeMap<String, String> =
        [("lunar".to_string(), String::new())].into();
    let clone = world.base.join("vendor");
    let away = world.base.join("vendor-away");
    fs::rename(&clone, &away).unwrap();
    let old = old_lunar(&project, &lock, &tmp, &moving);
    assert_eq!(old, OldLunar::Unread);
    let declarations = loaded_lunar(&project, &lock, &tmp, old).unwrap().unwrap();
    assert!(declarations.vendors.is_empty());
    // The clone is back: asked now, the commit would be read.
    fs::rename(&away, &clone).unwrap();
    assert_eq!(old_lunar(&project, &lock, &tmp, &moving), OldLunar::Read);
    let kinds = crate::build::vendor_graph::kinds(&project, &tmp, &lock);
    let unread = unread(&kinds, &moving, old);
    assert_eq!(unread, ["lunar".to_string()].into());
    let left = crate::build::vendor_graph::owners_except(&project, &tmp, &lock, &unread);
    assert!(left.urls.is_empty(), "{left:?}");
}

/// lunar moved at the URL that lunar.toml has, while lunar.lock records
/// a plugin with a scope: the candidate lock reads its old commit for
/// the old scope map, so the flag is checked before anything is fetched.
#[test]
fn moving_lunar_at_its_url_needs_the_flag_before_anything_is_fetched() {
    let (world, work, v1) = scoped_world("up-lunar-flag");
    let v2 = world.release(&work, &[("more.txt", "more\n".to_string())], "v2");
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![scoped_row("v1", &v1), scoped_row("v2", &v2)],
    );
    without_features(&world);
    let before = world.files();
    let yes = Answer::new(true);
    let err = world.update(&["lunar"], Some(&yes)).unwrap_err();
    let report = error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/lunar-example/vendor' --features"]
    );
    assert_eq!(world.files(), before);
    assert!(yes.shown.lock().unwrap().is_empty());
    let clone = world.base.join("vendor");
    assert_eq!(git(&clone, &["tag", "-l", "v2"]), "");
}

/// Without a plugin with a scope in lunar.lock, the candidate lock reads
/// no old commit, so moving lunar asks for no flag before the fetch: the
/// new release is fetched, and its flag goes through the trust check
/// with the other changes.
#[test]
fn moving_lunar_without_a_scope_needs_no_flag_for_its_old_commit() {
    let mut world = World::new("up-lunar-unscoped");
    let (work, v1) = world.lunar("");
    world.trust(LUNAR_URL);
    world.add(&["lunar"], None).unwrap();
    let v2 = world.release(&work, &[("more.txt", "more\n".to_string())], "v2");
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![row_at("v1", &v1), row_at("v2", &v2)],
    );
    without_features(&world);
    let before = world.files();
    let err = world.update(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert_eq!(world.files(), before);
    let clone = world.base.join("vendor");
    assert_eq!(git(&clone, &["tag", "-l", "v2"]), "v2");
    let yes = Answer::new(true);
    world.update(&["lunar"], Some(&yes)).unwrap();
    assert_eq!(
        Lock::load(&world.root)
            .unwrap()
            .vendor("lunar")
            .unwrap()
            .commit,
        v2
    );
    assert!(Trust::load(&world.root).unwrap().has_features(LUNAR_URL));
}

/// `vendor update lunar` after lunar's clone was removed: nothing of its
/// old commit was checked, so the candidate lock leaves it out of the
/// old scope map, though the full fetch that creates the clone again
/// brings that commit back. The old scope that names lunar-oem then
/// approves nothing: without a terminal, it is refused.
#[test]
fn an_old_commit_that_a_new_clone_brings_back_approves_no_old_scope() {
    let (world, work, v1) = scoped_world("up-clone-back");
    let v2 = world.release(&work, &[("more.txt", "more\n".to_string())], "v2");
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![scoped_row("v1", &v1), scoped_row("v2", &v2)],
    );
    let clone = world.base.join("vendor");
    remove_tree(&clone).unwrap();
    let before = world.files();
    let err = world.update(&["lunar"], None).unwrap_err();
    assert_eq!(code(&err), "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains("plugin tools-hook: the plugin would now act on"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    // The fetch brought the old commit back into the new clone.
    assert_eq!(git(&clone, &["cat-file", "-t", &v1]), "commit");
    // Run again, the clone is there and trust.toml has the flag for the
    // URL: the old commit is read, and its scope is kept.
    world.update(&["lunar"], None).unwrap();
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().commit, v2);
    let scope = &lock.plugin("tools-hook").unwrap().scope;
    assert!(scope.contains(&"lunar-oem".to_string()), "{scope:?}");
}

/// tools at `commit`, released as `tag`, requiring `requires` (vendors
/// with features), with its plugin tools-hook that has a hook.
fn hook_tools_row(tag: &str, commit: &str, requires: &[&str]) -> DerivedRelease {
    let mut release = row(tag, commit, Kind::Plugins);
    release.requires = requires
        .iter()
        .map(|id| VendorDep::Hard(id.to_string()))
        .collect();
    release.plugins = vec![DerivedPlugin {
        hooks: vec![crate::plugin::api::Stage::Plan],
        ..derived_plugin("tools-hook", EntryKind::Exec)
    }];
    release
}

/// The files that give the lunar repository in `work` the private
/// members lunar-priv, which requires tools, and lunar-base.
fn private_members(work: &Path) -> Vec<(&'static str, String)> {
    let root = fs::read_to_string(work.join("vendor.toml")).unwrap();
    vec![
        (
            "vendor.toml",
            root.replace(
                "members = [\"oems/oem\"]",
                "members = [\"oems/oem\", \"oems/priv\", \"oems/base\"]",
            ),
        ),
        (
            "oems/base/vendor.toml",
            "schema = 1\nid = \"lunar-base\"\nname = \"B\"\nnamespace = \"oems/base\"\nvisibility = \"private\"\nbranches = [\"*\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n".to_string(),
        ),
        (
            "oems/priv/vendor.toml",
            "schema = 1\nid = \"lunar-priv\"\nname = \"P\"\nnamespace = \"oems/priv\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [{ id = \"tools\", features = false }]\n\n[license]\nspdx = \"GPL-2.0-only\"\n".to_string(),
        ),
    ]
}

/// lunar v2 has the private members lunar-priv, which requires tools,
/// and lunar-base; its index row lists the public members only. A
/// `vendor update` that moves lunar takes them from the fetched commit: a
/// release of tools that hard-requires lunar-base is checked by the
/// candidate lock rather than refused before the fetch, and the hooks of
/// tools are not said to act on no vendor. A requirement that nothing
/// meets is still refused.
#[test]
fn moving_lunar_takes_its_private_members_from_the_new_commit() {
    let mut world = World::new("up-private");
    let (lunar_work, lunar_v1) = world.lunar("");
    let tools_toml = |requires: &str| {
        plugins_vendor_toml(
            "tools",
            &format!("requires = [{requires}]\n"),
            "p/tools-hook",
        )
    };
    let (tools_work, tools_v1) = world.hook_tools();
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world
        .add(&["lunar", "tools"], Some(&Answer::new(true)))
        .unwrap();
    let lunar_v2 = world.release(&lunar_work, &private_members(&lunar_work), "v2");
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![row_at("v1", &lunar_v1), row_at("v2", &lunar_v2)],
    );
    // tools v2 requires a vendor that nothing has: refused by the
    // candidate lock, nothing written.
    let tools_v2 = world.release(
        &tools_work,
        &[("vendor.toml", tools_toml("\"lunar\", \"lunar-none\""))],
        "v2",
    );
    world.publish(
        "tools",
        TOOLS_URL,
        vec![
            hook_tools_row("v1", &tools_v1, &["lunar"]),
            hook_tools_row("v2", &tools_v2, &["lunar", "lunar-none"]),
        ],
    );
    let before = world.files();
    let err = world.update(&[], Some(&Answer::new(true))).unwrap_err();
    assert!(
        format!("{err:#}").contains("requires names vendor lunar-none, which is not loaded"),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
    // tools v3 requires lunar-base.
    let tools_v3 = world.release(
        &tools_work,
        &[("vendor.toml", tools_toml("\"lunar\", \"lunar-base\""))],
        "v3",
    );
    world.publish(
        "tools",
        TOOLS_URL,
        vec![
            hook_tools_row("v1", &tools_v1, &["lunar"]),
            hook_tools_row("v2", &tools_v2, &["lunar", "lunar-none"]),
            hook_tools_row("v3", &tools_v3, &["lunar", "lunar-base"]),
        ],
    );
    let yes = Answer::new(true);
    world.update(&[], Some(&yes)).unwrap();
    let shown = yes.shown.lock().unwrap().clone();
    assert!(!shown.contains("its hooks act on no vendor"), "{shown}");
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar_v2);
    assert_eq!(lock.vendor("tools").unwrap().commit, tools_v3);
    let scope = &lock.plugin("tools-hook").unwrap().scope;
    assert!(scope.contains(&"lunar-priv".to_string()), "{scope:?}");
}

/// `vendor add lunar tools` in a new project: lunar v2 has the private
/// members of [`private_members`], its index row the public ones only,
/// and tools v2 hard-requires lunar-base. The requirement is left to the
/// candidate lock, which reads it at the fetched commit, and the hooks of
/// tools are not said to act on no vendor.
#[test]
fn adding_lunar_takes_its_private_members_from_the_new_commit() {
    let mut world = World::new("add-private");
    let (lunar_work, _) = world.lunar("");
    let lunar_v2 = world.release(&lunar_work, &private_members(&lunar_work), "v2");
    world.publish("lunar", LUNAR_URL, vec![row_at("v2", &lunar_v2)]);
    let (tools_work, tools_v1) = world.hook_tools();
    let tools_v2 = world.release(
        &tools_work,
        &[(
            "vendor.toml",
            plugins_vendor_toml(
                "tools",
                "requires = [\"lunar\", \"lunar-base\"]\n",
                "p/tools-hook",
            ),
        )],
        "v2",
    );
    world.publish(
        "tools",
        TOOLS_URL,
        vec![
            hook_tools_row("v1", &tools_v1, &["lunar"]),
            hook_tools_row("v2", &tools_v2, &["lunar", "lunar-base"]),
        ],
    );
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    let yes = Answer::new(true);
    world.add(&["lunar", "tools"], Some(&yes)).unwrap();
    let shown = yes.shown.lock().unwrap().clone();
    assert!(!shown.contains("its hooks act on no vendor"), "{shown}");
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar_v2);
    assert_eq!(lock.vendor("tools").unwrap().commit, tools_v2);
    let scope = &lock.plugin("tools-hook").unwrap().scope;
    assert!(scope.contains(&"lunar-priv".to_string()), "{scope:?}");
}

/// The index row of lunar v1 says that its member lunar-oem
/// hard-requires lunar-ghost; its vendor.toml does not. `vendor add
/// lunar` leaves the ID to the candidate lock (it may name a private
/// member), then refuses the release, since its member does not require
/// it: nothing is written.
#[test]
fn a_member_requirement_left_to_the_candidate_lock_must_be_in_the_release() {
    let mut world = World::new("add-deferred");
    let (_, lunar_v1) = world.lunar("");
    let mut lunar = row_at("v1", &lunar_v1);
    lunar.members[0].requires = vec![VendorDep::Hard("lunar-ghost".to_string())];
    world.publish("lunar", LUNAR_URL, vec![lunar]);
    world.trust(LUNAR_URL);
    let before = world.files();
    let err = world.add(&["lunar"], Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains(
            "lists vendor lunar-oem of lunar@v1 as requiring vendor lunar-ghost, but its vendor.toml does not require it"
        ),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
}

/// The index row of tools v2 hard-requires lunar-ghost; its vendor.toml
/// does not. With lunar moving, `vendor update` leaves the ID to the
/// candidate lock (it may name a private member of lunar), then refuses
/// the release, since tools does not require it: nothing is written.
#[test]
fn a_root_requirement_left_to_the_candidate_lock_must_be_in_the_release() {
    let mut world = World::new("up-deferred");
    let (lunar_work, lunar_v1) = world.lunar("");
    let (tools_work, tools_v1) = world.hook_tools();
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world
        .add(&["lunar", "tools"], Some(&Answer::new(true)))
        .unwrap();
    let lunar_v2 = world.release(&lunar_work, &[("README", "v2\n".to_string())], "v2");
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![row_at("v1", &lunar_v1), row_at("v2", &lunar_v2)],
    );
    let tools_v2 = world.release(&tools_work, &[("README", "v2\n".to_string())], "v2");
    world.publish(
        "tools",
        TOOLS_URL,
        vec![
            hook_tools_row("v1", &tools_v1, &["lunar"]),
            hook_tools_row("v2", &tools_v2, &["lunar", "lunar-ghost"]),
        ],
    );
    let before = world.files();
    let err = world.update(&[], Some(&Answer::new(true))).unwrap_err();
    assert_eq!(code(&err), "vendor.index_mismatch", "{err:#}");
    assert!(
        format!("{err:#}").contains(
            "lists vendor tools of tools@v2 as requiring vendor lunar-ghost, but its vendor.toml does not require it"
        ),
        "{err:#}"
    );
    assert_eq!(world.files(), before);
}

/// lunar v2 lists the plugin p/lunar-tune, whose plugin.toml does not
/// read, and a plugin of the project overrides it. The candidate lock
/// leaves the overridden plugin out, and the notes above the changes
/// come from what it read: `vendor update` moves lunar and tools, and
/// says that the hooks of tools act on no vendor.
#[test]
fn the_notes_of_a_moving_lunar_come_from_the_candidate_lock() {
    let mut world = World::new("up-overridden");
    let (lunar_work, lunar_v1) = world.lunar("");
    let (tools_work, tools_v1) = world.hook_tools();
    world.trust(LUNAR_URL);
    world.trust(TOOLS_URL);
    world
        .add(&["lunar", "tools"], Some(&Answer::new(true)))
        .unwrap();
    write(
        &world.root,
        "plugins/lunar-tune/plugin.toml",
        &plugin_toml("lunar-tune"),
    );
    write(&world.root, "plugins/lunar-tune/run.sh", "#!/bin/sh\n");
    let root = fs::read_to_string(lunar_work.join("vendor.toml")).unwrap();
    let lunar_v2 = world.release(
        &lunar_work,
        &[
            (
                "vendor.toml",
                root.replace(
                    "members = [\"oems/oem\"]",
                    "members = [\"oems/oem\"]\nplugins = [\"p/lunar-tune\"]",
                ),
            ),
            ("p/lunar-tune/plugin.toml", "name = \"other\"\n".to_string()),
        ],
        "v2",
    );
    world.publish(
        "lunar",
        LUNAR_URL,
        vec![row_at("v1", &lunar_v1), row_at("v2", &lunar_v2)],
    );
    let tools_v2 = world.release(&tools_work, &[("README", "v2\n".to_string())], "v2");
    world.publish(
        "tools",
        TOOLS_URL,
        vec![
            hook_tools_row("v1", &tools_v1, &["lunar"]),
            hook_tools_row("v2", &tools_v2, &["lunar"]),
        ],
    );
    let yes = Answer::new(true);
    world.update(&[], Some(&yes)).unwrap();
    let shown = yes.shown.lock().unwrap().clone();
    assert!(
        shown.contains("vendor tools: its hooks act on no vendor"),
        "{shown}"
    );
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar").unwrap().commit, lunar_v2);
    assert_eq!(lock.vendor("tools").unwrap().commit, tools_v2);
}

/// A vendor whose clone or locked commit is missing: nothing of it can be
/// read, so no `features = true` is asked for it. Another command stops
/// on what is missing before anything is fetched; `vendor update` of the
/// vendor itself fetches it again, its new commit through the usual
/// gates.
#[test]
fn a_missing_clone_or_commit_is_said_first_and_fetched_again_by_update() {
    let (world, v2, _) = world_with_a_new_requirement("up-no-clone");
    let clone = world.base.join("lunar-plugins");
    let said = |err: anyhow::Error, code: &str| {
        let report = error_report(&err);
        assert_eq!(report.code, code, "{err:#}");
        assert!(!format!("{err:#}").contains("features"), "{err:#}");
        assert!(
            !report.next.iter().any(|n| n.contains("--features")),
            "{report:?}"
        );
    };
    // The locked commit is not in the clone.
    let locked = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar-plugins")
        .unwrap()
        .commit
        .clone();
    let absent = "1".repeat(locked.len());
    let text = world.text("lunar.lock").unwrap();
    fs::write(
        world.root.join("lunar.lock"),
        text.replace(&locked, &absent),
    )
    .unwrap();
    let before = world.files();
    said(
        world.add(&["tools"], None).unwrap_err(),
        "vendor.commit_missing",
    );
    assert!(!world.base.join("tools").exists());
    assert_eq!(world.files(), before);
    // No clone at all.
    remove_tree(&clone).unwrap();
    said(
        world.add(&["tools"], None).unwrap_err(),
        "vendor.directory_invalid",
    );
    assert!(!world.base.join("tools").exists());
    assert_eq!(world.files(), before);
    let yes = Answer::new(true);
    let report = world.update(&["lunar-plugins"], Some(&yes)).unwrap();
    assert_eq!(report.updated[0].commit, v2);
    assert!(clone.join(".git").exists());
    let lock = Lock::load(&world.root).unwrap();
    assert_eq!(lock.vendor("lunar-plugins").unwrap().commit, v2);
    assert!(!Trust::load(&world.root).unwrap().has_features(PLUGINS_URL));
    // `vendor remove`: the clone of lunar-plugins, which now requires
    // tools, is gone again. Removing tools stops on it; removing
    // lunar-plugins itself only notes that its requires were not read.
    remove_tree(&clone).unwrap();
    let before = world.files();
    said(
        world.remove("tools", None).unwrap_err(),
        "vendor.directory_invalid",
    );
    assert_eq!(world.files(), before);
    let report = world.remove("lunar-plugins", None).unwrap();
    let note = report
        .notes
        .iter()
        .find(|note| note.starts_with("the requires of vendor lunar-plugins could not be read"))
        .unwrap_or_else(|| panic!("{:?}", report.notes));
    assert!(note.contains("does not exist"), "{note}");
    assert!(!note.contains("features"), "{note}");
}

/// lunar, lunar-plugins and tools added, extra published; lunar-plugins
/// locked by hand at a commit whose root vendor.toml has a byte that is
/// not UTF-8 in a comment (a kind that cannot be read), and a release v2
/// of tools published. The clone of lunar-plugins, that commit, and the
/// work tree of tools.
fn unreadable_world(name: &str) -> (World, PathBuf, String, PathBuf) {
    const EXTRA_URL: &str = "https://github.com/lunar-example/extra";
    let mut world = World::new(name);
    world.lunar("");
    world.plugins("lunar-plugins", PLUGINS_URL, "lunar", false);
    let (tools_work, tools_v1) = world.plugins("tools", TOOLS_URL, "lunar", false);
    world.plugins("extra", EXTRA_URL, "lunar", false);
    for url in [LUNAR_URL, PLUGINS_URL, TOOLS_URL, EXTRA_URL] {
        world.trust(url);
    }
    world
        .add(&["lunar", "lunar-plugins", "tools"], None)
        .unwrap();
    let clone = world.base.join("lunar-plugins");
    let mut bytes = b"# \xff\n".to_vec();
    bytes.extend(fs::read(clone.join("vendor.toml")).unwrap());
    fs::write(clone.join("vendor.toml"), bytes).unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "not utf-8"]);
    let broken = head(&clone);
    let locked = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar-plugins")
        .unwrap()
        .commit
        .clone();
    let text = world.text("lunar.lock").unwrap().replace(&locked, &broken);
    fs::write(world.root.join("lunar.lock"), text).unwrap();
    let tools_v2 = world.release(&tools_work, &[("v2.txt", "v2\n".to_string())], "v2");
    let release = |tag: &str, commit: &str| {
        let mut release = row(tag, commit, Kind::Plugins);
        release.requires = vec![VendorDep::Hard("lunar".to_string())];
        release.plugins = vec![derived_plugin("tools-probe", EntryKind::Exec)];
        release
    };
    world.publish(
        "tools",
        TOOLS_URL,
        vec![release("v1", &tools_v1), release("v2", &tools_v2)],
    );
    (world, clone, broken, tools_work)
}

/// A listed vendor whose clone and locked commit are there but whose kind
/// cannot be read counts as a repository with features: `vendor add`,
/// `vendor update` of another vendor and `vendor remove` need `features =
/// true` for its URL before anything is fetched.
#[test]
fn an_unreadable_kind_needs_the_flag_before_anything_is_fetched() {
    let (world, clone, broken, _) = unreadable_world("up-unreadable");
    let tools = world.base.join("tools");
    let before = world.files();
    let yes = Answer::new(true);
    let refused = |err: anyhow::Error| {
        let report = error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains(
                "vendor lunar-plugins: github.com/lunar-example/lunar-plugins puts code into the kernel build"
            ),
            "{err:#}"
        );
        assert_eq!(
            report.next,
            ["lunar trust add 'github.com/lunar-example/lunar-plugins' --features"]
        );
    };
    refused(world.add(&["extra"], Some(&yes)).unwrap_err());
    assert!(!world.base.join("extra").exists());
    assert_eq!(world.files(), before);
    refused(world.update(&["tools"], Some(&yes)).unwrap_err());
    assert_eq!(git(&tools, &["tag", "-l", "v2"]), "");
    assert_eq!(world.files(), before);
    refused(world.remove("tools", Some(&yes)).unwrap_err());
    assert_eq!(world.files(), before);
    assert!(yes.shown.lock().unwrap().is_empty());
    assert_eq!(head(&clone), broken);
    // With the flag, the commands get past the check, then read the
    // commit as a repository with features, as `vendor lock` does, which
    // its vendor.toml is not.
    trust_features(&world, PLUGINS_URL);
    for err in [
        world.add(&["extra"], None).unwrap_err(),
        world.update(&["tools"], None).unwrap_err(),
        world.remove("tools", None).unwrap_err(),
    ] {
        assert_ne!(error_report(&err).code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains("a vendor without features is not a vendor source"),
            "{err:#}"
        );
    }
    assert_eq!(world.files()[..2], before[..2]);
}

/// The vendor whose kind cannot be read moves itself: its old commit is
/// not read, so it needs no `features = true`, and the release that the
/// index pins replaces it.
#[test]
fn a_vendor_whose_kind_cannot_be_read_moves_without_the_flag() {
    let (world, _, broken, _) = unreadable_world("up-unreadable-moves");
    let yes = Answer::new(true);
    world.update(&["lunar-plugins"], Some(&yes)).unwrap();
    let commit = Lock::load(&world.root)
        .unwrap()
        .vendor("lunar-plugins")
        .unwrap()
        .commit
        .clone();
    assert_ne!(commit, broken);
    assert!(!Trust::load(&world.root).unwrap().has_features(PLUGINS_URL));
}
