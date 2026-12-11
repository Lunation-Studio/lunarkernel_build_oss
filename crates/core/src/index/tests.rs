// SPDX-License-Identifier: Apache-2.0
//! Index checks against local repositories that stand in for the remotes
//! of the entries ([`Remotes`]).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::check::{bless_with, check_with};
use super::format::{Derived, Entry, IndexFile};
use super::*;
use crate::infra::home::remove_tree;

const VENDOR_URL: &str = "https://github.com/lunar-example/vendor";
const PLUGINS_URL: &str = "https://github.com/lunar-example/plugins";

const INDEX: &str = "schema = 1\nhosts = [\n  \"github.com\",\n]\nreserved = [\n  {\n    prefix = \"lunar\",\n    url = \"https://github.com/lunar-example/\",\n  },\n]\n";

const LUNAR_ROOT: &str = "schema = 1\nid = \"lunar\"\nname = \"LunarKernel\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"oems/acme\", \"oems/secret\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
const ACME: &str = "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"oems/acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\", { id = \"lunar-plugins\", features = false }]\nplugins = [\"oems/acme/tools/probe\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
const SECRET: &str = "schema = 1\nid = \"secret\"\nname = \"Secret\"\nnamespace = \"oems/secret\"\nvisibility = \"private\"\nbranches = [\"*\"]\nplugins = [\"oems/secret/tools/hidden\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
const PLUGINS_ROOT: &str = "schema = 1\nid = \"lunar-plugins\"\nname = \"LunarKernel plugins\"\ndescription = \"Official lunar plugins\"\nvisibility = \"public\"\nplugins = [\"tools/hello\"]\n\n[license]\nspdx = \"Apache-2.0\"\n";

fn plugin(name: &str, extra: &str) -> String {
    format!(
        "name = \"{name}\"\nschema = 1\nversion = \"1\"\n{extra}\n[entry]\nexec = [\"run.sh\"]\n"
    )
}

/// git for building fixtures, away from the user's configuration.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        // The fixtures are their own repositories, whatever repository
        // the tests run in.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// [`git`] with `input` on its standard input.
fn git_input(dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

pub(crate) fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A bare repository that stands in for a remote, and a clone to commit
/// to it from.
struct Remote {
    work: PathBuf,
}

impl Remote {
    fn write(&self, path: &str, text: &str) -> &Self {
        write(&self.work, path, text);
        self
    }

    /// Commits everything and pushes it to main.
    fn commit(&self, message: &str) -> String {
        git(&self.work, &["add", "-A"]);
        git(
            &self.work,
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        git(
            &self.work,
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        );
        git(&self.work, &["rev-parse", "HEAD"])
    }

    /// Replaces every file with `files`, commits them to main and tags the
    /// commit `tag`.
    fn release(&self, tag: &str, files: &[(String, String)]) -> String {
        git(&self.work, &["rm", "-rq", "--ignore-unmatch", "."]);
        for (path, text) in files {
            self.write(path, text);
        }
        let commit = self.commit(tag);
        self.tag(tag, &commit);
        commit
    }

    /// Releases `files` as `tag` with the tree entries `entries` added: by
    /// directory (`""` for the root, which `files` must create), lines
    /// as `git mktree` reads them. They hold what a work tree cannot:
    /// submodules, names such as `..`, thousands of shared subtrees.
    fn release_with(&self, tag: &str, files: &[(String, String)], entries: &[(&str, Vec<String>)]) {
        git(&self.work, &["rm", "-rq", "--ignore-unmatch", "."]);
        for (path, text) in files {
            self.write(path, text);
        }
        git(&self.work, &["add", "-A"]);
        git(&self.work, &["commit", "-q", "--allow-empty", "-m", tag]);
        let mut tree = git(&self.work, &["rev-parse", "HEAD^{tree}"]);
        for (dir, lines) in entries {
            tree = self.with_entries(&tree, dir, lines);
        }
        let commit = git(&self.work, &["commit-tree", &tree, "-p", "HEAD", "-m", tag]);
        git(&self.work, &["update-ref", "HEAD", &commit]);
        git(
            &self.work,
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        );
        self.tag(tag, &commit);
    }

    /// Tree `tree` with `lines` added to its directory `dir`.
    fn with_entries(&self, tree: &str, dir: &str, lines: &[String]) -> String {
        let mut listed: Vec<String> = git(&self.work, &["ls-tree", tree])
            .lines()
            .map(str::to_string)
            .collect();
        if dir.is_empty() {
            listed.extend(lines.iter().cloned());
        } else {
            let (name, rest) = dir.split_once('/').unwrap_or((dir, ""));
            let line = listed
                .iter_mut()
                .find(|l| l.ends_with(&format!("\t{name}")))
                .unwrap_or_else(|| panic!("no {name} in {tree}"));
            let sub = line.split_whitespace().nth(2).unwrap().to_string();
            let sub = self.with_entries(&sub, rest, lines);
            *line = format!("040000 tree {sub}\t{name}");
        }
        let mut input = listed.join("\n");
        input.push('\n');
        git_input(&self.work, &["mktree"], &input)
    }

    /// Points `tag` at `commit` on the remote (moving it if it is there).
    fn tag(&self, tag: &str, commit: &str) {
        git(&self.work, &["tag", "-f", tag, commit]);
        git(
            &self.work,
            &["push", "-q", "-f", "origin", &format!("refs/tags/{tag}")],
        );
    }

    /// A commit on a branch other than main.
    fn side_commit(&self) -> String {
        git(&self.work, &["checkout", "-q", "-b", "side"]);
        git(&self.work, &["commit", "-q", "--allow-empty", "-m", "side"]);
        let side = git(&self.work, &["rev-parse", "HEAD"]);
        git(&self.work, &["push", "-q", "origin", "side"]);
        git(&self.work, &["checkout", "-q", "main"]);
        side
    }
}

struct Fixture {
    dir: PathBuf,
    tmp: PathBuf,
    index: PathBuf,
    remotes: Remotes,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lunar-index-{name}-{}", std::process::id()));
        let _ = remove_tree(&dir);
        let index = dir.join("index");
        fs::create_dir_all(&index).unwrap();
        git(&index, &["init", "-q", "-b", "main"]);
        write(&index, INDEX_FILE, INDEX);
        Self {
            tmp: dir.join("tmp"),
            dir,
            index,
            remotes: Remotes::default(),
        }
    }

    /// A remote that the URL `url` stands for.
    fn remote(&mut self, url: &str, name: &str) -> Remote {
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
        Remote { work }
    }

    /// The lunar repository with a public and a private member, tagged
    /// v0.1.0.
    fn lunar(&mut self) -> Remote {
        let remote = self.remote(VENDOR_URL, "vendor");
        remote
            .write("vendor.toml", LUNAR_ROOT)
            .write("oems/acme/vendor.toml", ACME)
            .write(
                "oems/acme/tools/probe/plugin.toml",
                &plugin("probe", "hooks = [\"plan\"]\n"),
            )
            .write("oems/secret/vendor.toml", SECRET)
            .write(
                "oems/secret/tools/hidden/plugin.toml",
                &plugin("hidden", ""),
            );
        let commit = remote.commit("lunar");
        remote.tag("v0.1.0", &commit);
        remote
    }

    /// The plugins repository, tagged v0.1.0.
    fn plugins(&mut self) -> Remote {
        let remote = self.remote(PLUGINS_URL, "plugins");
        remote.write("vendor.toml", PLUGINS_ROOT).write(
            "tools/hello/plugin.toml",
            &plugin(
                "hello",
                "description = \"Says hello\"\ncommands = [\"hello\"]\n",
            ),
        );
        let commit = remote.commit("plugins");
        remote.tag("v0.1.0", &commit);
        remote
    }

    fn entry(&self, id: &str, url: &str, releases: &[(&str, Option<&str>)]) {
        let releases: String = releases
            .iter()
            .map(|(tag, yanked)| {
                let yanked = yanked.map_or(String::new(), |y| format!("    yanked = \"{y}\",\n"));
                format!("  {{\n    tag = \"{tag}\",\n{yanked}  }},\n")
            })
            .collect();
        write(
            &self.index,
            &format!("vendors/{id}.toml"),
            &format!(
                "schema = 1\nid = \"{id}\"\nurl = \"{url}\"\nowners = [\n  \"someone\",\n]\nreleases = [\n{releases}]\n"
            ),
        );
    }

    fn commit_index(&self) -> String {
        git(&self.index, &["add", "-A"]);
        git(
            &self.index,
            &["commit", "-q", "--allow-empty", "-m", "index"],
        );
        git(&self.index, &["rev-parse", "HEAD"])
    }

    fn check(&self, base: Option<&str>, ids: &[&str]) -> CheckReport {
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        check_with(&self.index, base, &ids, &self.tmp, &self.remotes).unwrap()
    }

    fn bless(&self, ids: &[&str]) -> BlessReport {
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        bless_with(&self.index, &ids, &self.tmp, &self.remotes).unwrap()
    }

    fn derived(&self, id: &str) -> String {
        fs::read_to_string(self.index.join(format!("derived/{id}.toml"))).unwrap()
    }

    /// Both official entries at v0.1.0, blessed and committed.
    fn official(name: &str) -> (Self, Remote, Remote) {
        let mut fixture = Self::new(name);
        let lunar = fixture.lunar();
        let plugins = fixture.plugins();
        fixture.entry("lunar", VENDOR_URL, &[("v0.1.0", None)]);
        fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.0", None)]);
        let blessed = fixture.bless(&[]);
        assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
        (fixture, lunar, plugins)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = remove_tree(&self.dir);
    }
}

/// The code and message of each problem.
fn found(problems: &[crate::build::problem::Problem]) -> Vec<(String, String, String)> {
    problems
        .iter()
        .map(|p| (p.code.to_string(), p.file.clone(), p.message.clone()))
        .collect()
}

/// Asserts that exactly one problem has `code`, at `file`, with `text` in
/// its message.
fn assert_one(problems: &[crate::build::problem::Problem], code: &str, file: &str, text: &str) {
    let all = found(problems);
    let hits: Vec<_> = all
        .iter()
        .filter(|(c, f, m)| c == code && f == file && m.contains(text))
        .collect();
    assert_eq!(hits.len(), 1, "{code} {file} {text:?} in {all:#?}");
}

#[test]
fn an_annotated_release_tag_is_blessed_and_checked_at_its_commit() {
    let mut fixture = Fixture::new("annotated");
    let plugins = fixture.plugins();
    let commit = git(&plugins.work, &["rev-parse", "HEAD"]);
    git(
        &plugins.work,
        &["tag", "-f", "-a", "v0.1.0", "-m", "release", &commit],
    );
    git(
        &plugins.work,
        &["push", "-q", "-f", "origin", "refs/tags/v0.1.0"],
    );
    fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.0", None)]);
    let blessed = fixture.bless(&[]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    assert!(
        fixture
            .derived("lunar-plugins")
            .contains(&format!("commit = \"{commit}\"")),
        "{}",
        fixture.derived("lunar-plugins")
    );
    let report = fixture.check(None, &["lunar-plugins"]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked[0].commit, commit);
}

#[test]
fn bless_writes_what_each_release_declares_and_check_agrees() {
    let (fixture, lunar, _plugins) = Fixture::official("positive");
    let lunar_derived = fixture.derived("lunar");
    let plugins_derived = fixture.derived("lunar-plugins");
    let commit = git(&lunar.work, &["rev-parse", "HEAD"]);
    let expected_lunar = format!(
        "# Written by `lunar index bless`; do not edit.\nschema = 1\nid = \"lunar\"\n\nreleases = [\n  {{\n    tag = \"v0.1.0\",\n    commit = \"{commit}\",\n    kind = \"features\",\n    name = \"LunarKernel\",\n    license = \"GPL-2.0-only\",\n    namespace = \"\",\n    branches = [\n      \"*\",\n    ],\n\n    members = [\n      {{\n        id = \"acme\",\n        namespace = \"oems/acme\",\n        requires = [\n          \"lunar\",\n          {{\n            id = \"lunar-plugins\",\n            features = false,\n          }},\n        ],\n      }},\n    ],\n\n    plugins = [\n      {{\n        name = \"probe\",\n        vendor = \"acme\",\n        version = \"1\",\n        permission = \"sandbox\",\n        entry = \"exec\",\n        hooks = [\n          \"plan\",\n        ],\n      }},\n    ],\n  }},\n]\n"
    );
    assert_eq!(lunar_derived, expected_lunar);
    // The private member and its plugin are not shown.
    assert!(!lunar_derived.contains("secret"), "{lunar_derived}");
    assert!(!lunar_derived.contains("hidden"), "{lunar_derived}");
    assert!(
        plugins_derived.contains("kind = \"plugins\""),
        "{plugins_derived}"
    );
    assert!(
        plugins_derived.contains("commands = [\n          \"hello\",\n        ]"),
        "{plugins_derived}"
    );
    assert!(
        plugins_derived.contains("summary = \"Says hello\""),
        "{plugins_derived}"
    );
    assert!(!plugins_derived.contains("namespace"), "{plugins_derived}");

    // The whole index without the network, then each release read again.
    let report = fixture.check(None, &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.entries, 2);
    assert!(report.checked.is_empty());
    let report = fixture.check(None, &["lunar", "lunar-plugins"]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked.len(), 2);
    assert_eq!(report.checked[0].commit, commit);

    // Against a base: nothing new, nothing read.
    let base = fixture.commit_index();
    let report = fixture.check(Some(&base), &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert!(report.checked.is_empty());
    // The temporary repositories are gone.
    assert_eq!(fs::read_dir(&fixture.tmp).unwrap().count(), 0);
}

#[test]
fn a_new_release_is_read_and_the_merged_rows_stay_as_they_are() {
    let (fixture, _lunar, plugins) = Fixture::official("new-release");
    let base = fixture.commit_index();
    let before = fixture.derived("lunar-plugins");
    plugins.write(
        "tools/hello/plugin.toml",
        &plugin("hello", "permission = \"network\"\n"),
    );
    let second = plugins.commit("second");
    plugins.tag("v0.2.0", &second);
    fixture.entry(
        "lunar-plugins",
        PLUGINS_URL,
        &[("v0.1.0", None), ("v0.2.0", None)],
    );
    // Not blessed yet.
    let report = fixture.check(Some(&base), &[]);
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/lunar-plugins.toml",
        "[v0.1.0], and vendors/lunar-plugins.toml lists [v0.1.0, v0.2.0]",
    );
    let blessed = fixture.bless(&["lunar-plugins"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    assert_eq!(blessed.written, ["derived/lunar-plugins.toml"]);
    assert_eq!(blessed.added.len(), 1);
    assert_eq!(blessed.added[0].commit, second);
    let after = fixture.derived("lunar-plugins");
    // The first row is kept byte for byte; the new one is added after it.
    let kept = before.trim_end_matches("]\n");
    assert!(after.starts_with(kept), "{before}\n---\n{after}");
    assert!(after.contains("permission = \"network\""), "{after}");
    let report = fixture.check(Some(&base), &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked.len(), 1);
    assert_eq!(report.checked[0].tag, "v0.2.0");
    // A second bless has nothing to add and writes nothing.
    let again = fixture.bless(&[]);
    assert!(
        again.written.is_empty() && again.added.is_empty(),
        "{again:?}"
    );
    // Merged releases keep their order.
    let merged = fixture.commit_index();
    fixture.entry(
        "lunar-plugins",
        PLUGINS_URL,
        &[("v0.2.0", None), ("v0.1.0", None)],
    );
    let report = fixture.check(Some(&merged), &[]);
    assert_one(
        &report.problems,
        "E-INDEX-FROZEN",
        "vendors/lunar-plugins.toml",
        "release v0.1.0 was removed or moved",
    );
}

#[test]
fn bless_adds_rows_and_never_rewrites_or_drops_one() {
    let (fixture, _lunar, plugins) = Fixture::official("bless-keeps");
    let moved = plugins.write("NOTICE", "moved\n").commit("moved");
    plugins.tag("v0.1.0", &moved);
    plugins.tag("v0.1.1", &moved);
    fixture.entry(
        "lunar-plugins",
        PLUGINS_URL,
        &[("v0.1.0", None), ("v0.1.1", None)],
    );
    // A derived file that the check cannot read is left alone, even when
    // its release could be read again.
    let path = fixture.index.join("derived/lunar-plugins.toml");
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(0xff);
    fs::write(&path, &bytes).unwrap();
    let blessed = fixture.bless(&["lunar-plugins"]);
    assert!(blessed.written.is_empty(), "{blessed:?}");
    assert_one(
        &blessed.problems,
        "E-INDEX",
        "derived/lunar-plugins.toml",
        "the file is not UTF-8",
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    // A row whose release left vendors/ stays, and nothing is written.
    bytes.pop();
    fs::write(&path, &bytes).unwrap();
    fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.1", None)]);
    let blessed = fixture.bless(&["lunar-plugins"]);
    assert!(blessed.written.is_empty(), "{blessed:?}");
    assert_one(
        &blessed.problems,
        "E-INDEX",
        "derived/lunar-plugins.toml",
        "the row of release v0.1.0 has no release in vendors/lunar-plugins.toml",
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_moved_tag_is_found_and_the_release_is_replaced_by_a_new_tag() {
    let (fixture, _lunar, plugins) = Fixture::official("moved");
    let base = fixture.commit_index();
    let moved = plugins.write("NOTICE", "moved\n").commit("moved");
    plugins.tag("v0.1.0", &moved);
    // Reading the release again finds the tag elsewhere.
    let report = fixture.check(None, &["lunar-plugins"]);
    assert_one(
        &report.problems,
        "E-INDEX-RELEASE",
        "derived/lunar-plugins.toml",
        "release v0.1.0: the row is not what lunar reads at commit",
    );
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    assert!(
        report.problems[0].message.contains("(commit)"),
        "{:?}",
        report.problems
    );
    // The merged row stays: yank it and release a new tag.
    plugins.tag("v0.1.1", &moved);
    fixture.entry(
        "lunar-plugins",
        PLUGINS_URL,
        &[("v0.1.0", Some("the tag was moved")), ("v0.1.1", None)],
    );
    let before = fixture.derived("lunar-plugins");
    let blessed = fixture.bless(&[]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    assert_eq!(blessed.added.len(), 1);
    let after = fixture.derived("lunar-plugins");
    assert!(after.starts_with(before.trim_end_matches("]\n")), "{after}");
    let report = fixture.check(Some(&base), &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked.len(), 1);
    assert_eq!(report.checked[0].commit, moved);
}

#[test]
fn releases_that_the_index_does_not_take_are_refused() {
    let mut fixture = Fixture::new("refused");
    let plugins = fixture.plugins();
    let side = plugins.side_commit();
    plugins.tag("off-main", &side);
    // An annotated tag of a tree, not a commit.
    let tree = git(&plugins.work, &["rev-parse", "HEAD^{tree}"]);
    git(&plugins.work, &["tag", "-a", "-m", "tree", "a-tree", &tree]);
    git(&plugins.work, &["push", "-q", "origin", "refs/tags/a-tree"]);
    let cases: &[(&str, &str)] = &[
        ("missing", "the remote has no tag missing"),
        ("off-main", "is not on the main branch of the URL"),
        ("a-tree", "tag a-tree does not point to a commit"),
        ("other-id", "is not the ID of the entry"),
        ("private", "visibility is private"),
        ("branch", "a vendor of a source repository"),
        ("linked", "tools/hello/plugin.toml is not a regular file"),
    ];
    let annotate = |tag: &str, text: &str| {
        plugins.write("vendor.toml", text);
        let commit = plugins.commit(tag);
        plugins.tag(tag, &commit);
    };
    annotate(
        "other-id",
        &PLUGINS_ROOT.replace("\"lunar-plugins\"", "\"lunar-other\""),
    );
    annotate(
        "private",
        &PLUGINS_ROOT.replace("\"public\"", "\"private\""),
    );
    annotate(
        "branch",
        "schema = 1\nid = \"lunar-plugins\"\nname = \"Source\"\nnamespace = \"groups/oplus\"\nvisibility = \"public\"\nbranches = [\"*\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    // A plugin.toml that is a link.
    plugins.write("vendor.toml", PLUGINS_ROOT);
    let manifest = plugins.work.join("tools/hello/plugin.toml");
    fs::remove_file(&manifest).unwrap();
    std::os::unix::fs::symlink("../../vendor.toml", &manifest).unwrap();
    let linked = plugins.commit("linked");
    plugins.tag("linked", &linked);
    for (tag, text) in cases {
        fixture.entry("lunar-plugins", PLUGINS_URL, &[(tag, None)]);
        let blessed = fixture.bless(&[]);
        assert!(blessed.written.is_empty(), "{tag}: {blessed:?}");
        assert_one(
            &blessed.problems,
            "E-INDEX-RELEASE",
            "vendors/lunar-plugins.toml",
            text,
        );
    }
    // Nothing of a refused release is left behind.
    assert_eq!(fs::read_dir(&fixture.tmp).unwrap().count(), 0);
}

#[test]
fn a_release_larger_than_the_limit_is_not_read() {
    let mut fixture = Fixture::new("large");
    let plugins = fixture.plugins();
    // Data that does not compress.
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let noise: String = (0..400_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'!' + (state % 90) as u8)
        })
        .collect();
    plugins.write("blob.txt", &noise);
    let commit = plugins.commit("large");
    plugins.tag("v0.2.0", &commit);
    fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.2.0", None)]);
    fixture.remotes.bytes = Some(200_000);
    let blessed = fixture.bless(&[]);
    assert_one(
        &blessed.problems,
        "E-INDEX-RELEASE",
        "vendors/lunar-plugins.toml",
        provenance_too_large(),
    );
    fixture.remotes.bytes = None;
    let blessed = fixture.bless(&[]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
}

fn provenance_too_large() -> &'static str {
    crate::build::provenance::TOO_LARGE
}

#[test]
fn the_policy_of_index_toml_decides_which_urls_an_entry_may_have() {
    let (fixture, _lunar, _plugins) = Fixture::official("policy");
    // A reserved ID on another owner's URL, and a host the index does not
    // list: neither is fetched.
    fixture.entry(
        "lunar-extra",
        "https://github.com/someone/lunar-extra",
        &[("v1", None)],
    );
    fixture.entry(
        "elsewhere",
        "https://gitlab.com/someone/elsewhere",
        &[("v1", None)],
    );
    fixture.entry(
        "twice",
        "https://github.com/lunar-example/plugins.git",
        &[("v1", None)],
    );
    // Another case is the same repository on GitHub.
    fixture.entry(
        "upper-case",
        "https://github.com/lunar-example/Plugins",
        &[("v1", None)],
    );
    // A member of lunar.
    fixture.entry("acme", "https://github.com/someone/acme", &[("v1", None)]);
    let report = fixture.check(None, &["lunar-extra", "elsewhere", "twice"]);
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/upper-case.toml",
        "url is the URL of entry lunar-plugins too",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/acme.toml",
        "id acme is also a member of entry lunar (release v0.1.0)",
    );
    assert!(report.checked.is_empty(), "{report:?}");
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/lunar-extra.toml",
        "id lunar-extra is reserved by index.toml for URLs that start with https://github.com/lunar-example/",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/elsewhere.toml",
        "url names host gitlab.com, which hosts of index.toml does not list",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/twice.toml",
        "url is the URL of entry lunar-plugins too",
    );
    // Without derived files, each entry says to bless it.
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/elsewhere.toml",
        "run `lunar index bless elsewhere`",
    );
    let blessed = fixture.bless(&["elsewhere"]);
    assert!(blessed.written.is_empty());
    assert_one(
        &blessed.problems,
        "E-INDEX",
        "vendors/elsewhere.toml",
        "hosts of index.toml",
    );
}

#[test]
fn a_change_judges_its_releases_by_the_policy_of_its_base() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("base-policy");
    let base = fixture.commit_index();
    const ELSEWHERE: &str = "https://gitlab.com/someone/elsewhere";
    let remote = fixture.remote(ELSEWHERE, "elsewhere");
    remote
        .write(
            "vendor.toml",
            &PLUGINS_ROOT.replace("\"lunar-plugins\"", "\"elsewhere\""),
        )
        .write("tools/hello/plugin.toml", &plugin("hello", ""));
    let commit = remote.commit("elsewhere");
    remote.tag("v1", &commit);
    // The change allows another host and adds an entry there at once.
    write(
        &fixture.index,
        INDEX_FILE,
        &INDEX.replace("\"github.com\",\n", "\"github.com\",\n  \"gitlab.com\",\n"),
    );
    fixture.entry("elsewhere", ELSEWHERE, &[("v1", None)]);
    let report = fixture.check(Some(&base), &[]);
    assert!(report.checked.is_empty(), "{report:?}");
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/elsewhere.toml",
        "host gitlab.com",
    );
    // Once the policy is merged, the next change may use it.
    fs::remove_file(fixture.index.join("vendors/elsewhere.toml")).unwrap();
    let next = fixture.commit_index();
    fixture.entry("elsewhere", ELSEWHERE, &[("v1", None)]);
    let blessed = fixture.bless(&["elsewhere"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let report = fixture.check(Some(&next), &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked.len(), 1, "{report:?}");
}

#[test]
fn what_the_base_merged_stays() {
    let (fixture, _lunar, _plugins) = Fixture::official("frozen");
    let base = fixture.commit_index();
    let lunar = fixture.derived("lunar");
    let plugins = fixture.derived("lunar-plugins");
    // Another commit in a merged row.
    let commit_line = lunar
        .lines()
        .find(|l| l.contains("commit = "))
        .unwrap()
        .to_string();
    write(
        &fixture.index,
        "derived/lunar.toml",
        &lunar.replace(
            &commit_line,
            &format!("    commit = \"{}\",", "b".repeat(40)),
        ),
    );
    // Another URL, and the release removed (with its row).
    fixture.entry(
        "lunar-plugins",
        "https://github.com/lunar-example/moved",
        &[("v0.2.0", None)],
    );
    let report = fixture.check(Some(&base), &[]);
    assert_one(
        &report.problems,
        "E-INDEX-FROZEN",
        "derived/lunar.toml",
        "the row of release v0.1.0 changed",
    );
    assert_one(
        &report.problems,
        "E-INDEX-FROZEN",
        "vendors/lunar-plugins.toml",
        "url changed from",
    );
    assert_one(
        &report.problems,
        "E-INDEX-FROZEN",
        "vendors/lunar-plugins.toml",
        "release v0.1.0 was removed or moved",
    );
    // An entry removed.
    write(&fixture.index, "derived/lunar.toml", &lunar);
    fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.0", None)]);
    write(&fixture.index, "derived/lunar-plugins.toml", &plugins);
    fs::remove_file(fixture.index.join("vendors/lunar-plugins.toml")).unwrap();
    fs::remove_file(fixture.index.join("derived/lunar-plugins.toml")).unwrap();
    let report = fixture.check(Some(&base), &[]);
    assert_one(
        &report.problems,
        "E-INDEX-FROZEN",
        "vendors/lunar-plugins.toml",
        "entry lunar-plugins was removed",
    );
    // The member acme of lunar requires it.
    assert_one(
        &report.problems,
        "E-INDEX-DEP",
        "derived/lunar.toml",
        "vendor acme requires { id = \"lunar-plugins\", features = false }, which no entry of the index provides",
    );
}

#[test]
fn hard_dependencies_resolve_against_the_index_by_kind() {
    let (fixture, lunar, _plugins) = Fixture::official("deps");
    let base = fixture.commit_index();
    // A P that requires the member acme (a vendor with features) is fine;
    // naming the P as a vendor with features, or the member with
    // features = false, is not.
    let extra = |id: &str, requires: &str| {
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"Extra\"\nvisibility = \"public\"\nrequires = [{requires}]\n\n[license]\nspdx = \"MIT\"\n"
        )
    };
    let mut fixture = fixture;
    for (id, requires) in [
        ("good", "\"acme\""),
        ("wrong-p", "\"lunar-plugins\""),
        ("wrong-member", "{ id = \"acme\", features = false }"),
        (
            "absent",
            "\"nobody\", { id = \"maybe\", features = false, optional = true }",
        ),
    ] {
        let url = format!("https://github.com/someone/{id}");
        let remote = fixture.remote(&url, id);
        remote.write("vendor.toml", &extra(id, requires));
        let commit = remote.commit(id);
        remote.tag("v1", &commit);
        fixture.entry(id, &url, &[("v1", None)]);
    }
    let blessed = fixture.bless(&[]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let report = fixture.check(Some(&base), &[]);
    assert_eq!(report.checked.len(), 4, "{report:?}");
    let deps: Vec<_> = found(&report.problems)
        .into_iter()
        .filter(|(c, _, _)| c == "E-INDEX-DEP")
        .collect();
    assert_eq!(deps.len(), 3, "{deps:#?}");
    assert_one(
        &report.problems,
        "E-INDEX-DEP",
        "derived/wrong-p.toml",
        "requires names vendor lunar-plugins, a vendor without features",
    );
    assert_one(
        &report.problems,
        "E-INDEX-DEP",
        "derived/wrong-member.toml",
        "but vendor acme has features",
    );
    assert_one(
        &report.problems,
        "E-INDEX-DEP",
        "derived/absent.toml",
        "requires names vendor nobody, which no entry of the index provides",
    );
    // A yanked latest release does not count, and yanking every release
    // of a dependency does not break its dependents.
    let _ = lunar;
    fixture.entry(
        "wrong-p",
        "https://github.com/someone/wrong-p",
        &[("v1", Some("broken"))],
    );
    fixture.entry("lunar", VENDOR_URL, &[("v0.1.0", Some("superseded"))]);
    let report = fixture.check(None, &[]);
    assert!(
        !found(&report.problems)
            .iter()
            .any(|(_, f, _)| f == "derived/wrong-p.toml" || f == "derived/good.toml"),
        "{:?}",
        report.problems
    );
}

#[test]
fn the_files_of_the_index_must_keep_its_layout() {
    let (fixture, _lunar, _plugins) = Fixture::official("layout");
    let lunar = fixture.derived("lunar");
    // Hand edits to the layout: a comment, a line break.
    write(
        &fixture.index,
        "derived/lunar.toml",
        &lunar.replace("releases = [", "# Edited.\nreleases = ["),
    );
    write(
        &fixture.index,
        "derived/lunar-plugins.toml",
        &format!("{}\n", fixture.derived("lunar-plugins")),
    );
    // Strays: a derived file without an entry, another file, a link, a
    // file whose name is not its ID, an unknown key, a newer schema.
    write(
        &fixture.index,
        "derived/ghost.toml",
        "schema = 1\nid = \"ghost\"\nreleases = []\n",
    );
    write(&fixture.index, "vendors/README.md", "entries\n");
    std::os::unix::fs::symlink("lunar.toml", fixture.index.join("vendors/alias.toml")).unwrap();
    write(
        &fixture.index,
        "vendors/named.toml",
        "schema = 1\nid = \"other\"\nurl = \"https://github.com/a/b\"\nowners = [\"x\"]\nreleases = [{ tag = \"v1\" }]\n",
    );
    write(
        &fixture.index,
        "vendors/extra.toml",
        "schema = 1\nid = \"extra\"\nurl = \"https://github.com/a/c\"\nowners = [\"x\"]\nreleases = [{ tag = \"v1\" }]\nlicense = \"MIT\"\n",
    );
    write(&fixture.index, "vendors/newer.toml", "schema = 2\n");
    write(
        &fixture.index,
        "vendors/big.toml",
        &"#".repeat(MAX_FILE as usize + 1),
    );
    let report = fixture.check(None, &[]);
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/lunar.toml",
        "edited by hand",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/lunar-plugins.toml",
        "edited by hand",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/ghost.toml",
        "vendors/ghost.toml does not exist",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/README.md",
        "holds only <id>.toml files",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/alias.toml",
        "is not a regular file",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/named.toml",
        "id other must be the file name, named",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/extra.toml",
        "unknown field `license`",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/newer.toml",
        "unsupported schema 2",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/big.toml",
        "larger than 1048576 bytes",
    );
    // Nothing that the broken files might provide is reported missing.
    assert!(
        !found(&report.problems)
            .iter()
            .any(|(c, _, _)| c == "E-INDEX-DEP"),
        "{:?}",
        report.problems
    );
    // A base read from git objects refuses the same files.
    let base = fixture.commit_index();
    let snapshot = tree::Snapshot::at(&fixture.index, &base, &fixture.tmp).unwrap();
    assert_one(
        &snapshot.problems,
        "E-INDEX",
        "vendors/alias.toml",
        "vendors/ holds only <id>.toml files, and alias.toml is not one",
    );
    assert_one(
        &snapshot.problems,
        "E-INDEX",
        "vendors/big.toml",
        "larger than 1048576 bytes",
    );
    // bless leaves a hand-edited file alone.
    let blessed = fixture.bless(&["lunar"]);
    assert!(blessed.written.is_empty(), "{blessed:?}");
    assert_one(
        &blessed.problems,
        "E-INDEX",
        "derived/lunar.toml",
        "edited by hand",
    );
}

#[test]
fn an_index_has_at_most_its_number_of_entries() {
    let fixture = Fixture::new("entries");
    for i in 0..=MAX_ENTRIES {
        write(&fixture.index, &format!("vendors/v{i}.toml"), "");
    }
    let report = fixture.check(None, &[]);
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors",
        "the index has 2001 entries; it may have at most 2000",
    );
}

#[test]
fn the_check_runs_no_cargo_and_asks_no_rewritten_url() {
    const CHILD: &str = "LUNAR_TEST_INDEX_CHILD";
    if let Some(mode) = std::env::var_os(CHILD) {
        let mode = mode.to_string_lossy().into_owned();
        let mut fixture = Fixture::new(&format!("child-{mode}"));
        let plugins = fixture.remote(PLUGINS_URL, "plugins");
        plugins
            .write(
                "vendor.toml",
                &PLUGINS_ROOT.replace("\"tools/hello\"", "\"tools/hello\", \"tools/rusty\""),
            )
            .write("tools/hello/plugin.toml", &plugin("hello", ""))
            .write(
                "tools/rusty/plugin.toml",
                "name = \"rusty\"\nschema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\ncargo = \"rusty\"\n",
            )
            .write("tools/rusty/Cargo.toml", "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nbuild = \"build.rs\"\n")
            .write("tools/rusty/build.rs", "fn main() { panic!(\"built\") }\n")
            .write("tools/rusty/src/main.rs", "fn main() {}\n");
        let commit = plugins.commit("rusty");
        plugins.tag("v0.1.0", &commit);
        fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.0", None)]);
        let blessed = fixture.bless(&[]);
        if mode == "rewrite" {
            assert_one(
                &blessed.problems,
                "E-INDEX-RELEASE",
                "vendors/lunar-plugins.toml",
                "the URL is rewritten by git configuration",
            );
            return;
        }
        assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
        let report = fixture.check(None, &["lunar-plugins"]);
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.checked.len(), 1);
        return;
    }
    let dir = std::env::temp_dir().join(format!("lunar-index-parent-{}", std::process::id()));
    let _ = remove_tree(&dir);
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let marker = dir.join("called");
    for tool in ["cargo", "rustc"] {
        let path = bin.join(tool);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$0 $*\" >> '{}'\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&path, permissions).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    // The child's global git configuration rewrites the URL that stands
    // for the remote, to the remote itself.
    let config = dir.join("gitconfig");
    let child = |mode: &str, global: &Path| {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "index::tests::the_check_runs_no_cargo_and_asks_no_rewritten_url",
                "--nocapture",
            ])
            .env(CHILD, mode)
            .env("PATH", &path)
            .env("GIT_CONFIG_GLOBAL", global)
            .output()
            .unwrap();
        assert!(output.status.success(), "{mode}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    };
    child("plain", Path::new("/dev/null"));
    assert!(
        !marker.exists(),
        "{}",
        fs::read_to_string(&marker).unwrap_or_default()
    );
    // The child's fixture directory ends in its own process ID: rewrite
    // every URL that starts like it.
    let stand_in = std::env::temp_dir().join("lunar-index-child-rewrite-");
    fs::write(
        &config,
        format!(
            "[url \"file:///nonexistent/\"]\n\tinsteadOf = file://{}\n",
            stand_in.display()
        ),
    )
    .unwrap();
    child("rewrite", &config);
    let _ = remove_tree(&dir);
}

#[test]
fn the_schemas_name_the_keys_that_the_files_take() {
    let keys = |schema: serde_json::Value| -> (Vec<String>, Vec<String>) {
        let properties = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let required = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        (properties, required)
    };
    let full_index = IndexFile {
        schema: 1,
        hosts: Some(vec!["github.com".to_string()]),
        reserved: vec![format::Reserved {
            prefix: "lunar".to_string(),
            url: "https://github.com/x/".to_string(),
        }],
    };
    let full_entry = Entry {
        schema: 1,
        id: "x".to_string(),
        url: "https://github.com/x/y".to_string(),
        owners: vec!["a".to_string()],
        releases: vec![format::Release {
            tag: "v1".to_string(),
            yanked: Some("why".to_string()),
        }],
    };
    for (schema, value, minimal) in [
        (
            schema::index(),
            serde_json::to_value(&full_index).unwrap(),
            "schema = 1\n",
        ),
        (
            schema::entry(),
            serde_json::to_value(&full_entry).unwrap(),
            "schema = 1\nid = \"x\"\nurl = \"https://github.com/x/y\"\nowners = [\"a\"]\nreleases = [{ tag = \"v1\" }]\n",
        ),
    ] {
        let (properties, required) = keys(schema);
        let mut written: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        written.sort();
        let mut sorted = properties.clone();
        sorted.sort();
        assert_eq!(sorted, written);
        // The minimal file has exactly the required keys.
        let table: toml::Table = toml::from_str(minimal).unwrap();
        let mut minimal_keys: Vec<String> = table.keys().cloned().collect();
        minimal_keys.sort();
        let mut required = required;
        required.sort();
        assert_eq!(minimal_keys, required);
    }
    assert!(IndexFile::parse("schema = 1\n").is_ok());
    assert!(Entry::parse("schema = 1\nid = \"x\"\nurl = \"https://github.com/x/y\"\nowners = [\"a\"]\nreleases = [{ tag = \"v1\" }]\n").is_ok());
    let _: Option<Derived> = None;
}
#[test]
fn an_index_toml_that_cannot_be_read_is_named() {
    let fixture = Fixture::new("unreadable");
    fs::write(fixture.index.join(INDEX_FILE), b"schema = 1\n\xff\n").unwrap();
    let err = check_with(&fixture.index, None, &[], &fixture.tmp, &fixture.remotes).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("index.toml: the file is not UTF-8"), "{text}");
    let err = bless_with(&fixture.index, &[], &fixture.tmp, &fixture.remotes).unwrap_err();
    assert!(format!("{err:#}").contains("not UTF-8"), "{err:#}");
}

/// The files of a release, by path.
type Files = Vec<(String, String)>;

const KIT_URL: &str = "https://github.com/someone/acme-kit";

/// The root vendor.toml of a repository with features other than lunar's,
/// entry acme-kit, with `namespace` and `extra` keys (before the license).
fn kit_root(id: &str, namespace: &str, extra: &str) -> String {
    format!(
        "schema = 1\nid = \"{id}\"\nname = \"Acme kit\"\nnamespace = \"{namespace}\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n{extra}\n[license]\nspdx = \"GPL-2.0-only\"\n"
    )
}

/// The vendor.toml of the member `id` in `dir`, which requires lunar.
fn kit_member(id: &str, dir: &str) -> String {
    format!(
        "schema = 1\nid = \"{id}\"\nname = \"Member\"\nnamespace = \"{dir}\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
    )
}

/// The files of acme-kit: root namespace acme, the member acme-sub in
/// acme/sub, a feature acme/drv/x with a Rust source, a subsystem, a
/// header and a plugin with the data directory gendata; `change` edits
/// them (a path with an empty text is removed).
fn kit_files(change: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut files: BTreeMap<String, String> = [
        (
            "vendor.toml",
            kit_root(
                "acme-kit",
                "acme",
                "members = [\"acme/sub\"]\nplugins = [\"tools/gen\"]\n",
            ),
        ),
        ("acme/sub/vendor.toml", kit_member("acme-sub", "acme/sub")),
        (
            "acme/drv/subsystem.toml",
            "title = \"Drivers\"\n".to_string(),
        ),
        ("acme/drv/x/manifest.toml", "title = \"X\"\n".to_string()),
        ("acme/drv/x/src/lib.rs", "// x\n".to_string()),
        ("acme/sub/y/manifest.toml", "title = \"Y\"\n".to_string()),
        ("include/acme/x.h", "/* x */\n".to_string()),
        (
            "tools/gen/plugin.toml",
            plugin("gen", "hooks = [\"plan\"]\ndata = [\"gendata\"]\n"),
        ),
    ]
    .into_iter()
    .map(|(p, t)| (p.to_string(), t))
    .collect();
    for (path, text) in change {
        if text.is_empty() {
            files.remove(*path);
        } else {
            files.insert(path.to_string(), text.to_string());
        }
    }
    files.into_iter().collect()
}

/// Blesses `id` at `tag` alone, from a fresh derived file.
fn bless_alone(fixture: &Fixture, id: &str, url: &str, tag: &str) -> BlessReport {
    let _ = fs::remove_file(fixture.index.join(format!("derived/{id}.toml")));
    fixture.entry(id, url, &[(tag, None)]);
    fixture.bless(&[id])
}

#[test]
fn another_repository_with_features_is_blessed_and_checked() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    kit.release("v1", &kit_files(&[]));
    fixture.entry("acme-kit", KIT_URL, &[("v1", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let derived = fixture.derived("acme-kit");
    for line in [
        "kind = \"features\"",
        "namespace = \"acme\"",
        "id = \"acme-sub\"",
        "namespace = \"acme/sub\"",
        "rust = true",
        "name = \"gen\"",
    ] {
        assert!(derived.contains(line), "{line}: {derived}");
    }
    let report = fixture.check(None, &[]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let report = fixture.check(None, &["acme-kit"]);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.checked.len(), 1, "{report:?}");
    // What the client reads after it fetched the release: the requires
    // of the root and of its member, lunar outside the repository.
    let fetched = super::fetch::fetch_release(
        &fixture.tmp,
        fixture.remotes.transport(KIT_URL),
        "v1",
        fixture.remotes.fetch_bytes(),
        super::fetch::History::Shallow,
    )
    .unwrap();
    let requires = super::derive::declared_requires(&fetched).unwrap();
    assert_eq!(requires.len(), 2, "{requires:?}");
}

#[test]
fn the_rust_key_says_whether_a_feature_holds_a_rust_source() {
    let (mut fixture, lunar, _plugins) = Fixture::official("kit-rust");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let without = [("acme/drv/x/src/lib.rs", "")];
    let cases: &[(&str, Vec<(String, String)>)] = &[
        ("plain", kit_files(&without)),
        (
            "patches",
            kit_files(&[without[0], ("acme/drv/x/patches/a.rs", "// a\n")]),
        ),
        // A skipped top-level directory, and a data directory of the
        // plugin with a definition that is not a feature: neither is read
        // for features.
        (
            "skipped",
            kit_files(&[
                without[0],
                (
                    "vendor.toml",
                    &kit_root(
                        "acme-kit",
                        "acme",
                        "members = [\"acme/sub\"]\nplugins = [\"tools/gen\"]\nskip = [\"extra\"]\n",
                    ),
                ),
                ("extra/z/manifest.toml", "title = \"Z\"\n"),
                ("extra/z/a.rs", "// z\n"),
            ]),
        ),
        (
            "data",
            kit_files(&[
                without[0],
                ("gendata/z/subsystem.toml", "title = \"Z\"\n"),
                ("gendata/z/a.rs", "// z\n"),
            ]),
        ),
    ];
    for (tag, files) in cases {
        kit.release(tag, files);
        let blessed = bless_alone(&fixture, "acme-kit", KIT_URL, tag);
        assert!(blessed.problems.is_empty(), "{tag}: {:?}", blessed.problems);
        let derived = fixture.derived("acme-kit");
        assert!(derived.contains("namespace = \"acme\""), "{tag}: {derived}");
        assert!(!derived.contains("rust"), "{tag}: {derived}");
    }
    // lunar's own entry has the key too; its first row stays as it was.
    let before = fixture.derived("lunar");
    assert!(!before.contains("rust"), "{before}");
    lunar
        .write("mm/x/manifest.toml", "title = \"X\"\n")
        .write("mm/x/a.rs", "// x\n");
    let commit = lunar.commit("rust");
    lunar.tag("v0.2.0", &commit);
    fixture.entry("lunar", VENDOR_URL, &[("v0.1.0", None), ("v0.2.0", None)]);
    let blessed = fixture.bless(&["lunar"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let after = fixture.derived("lunar");
    assert!(after.starts_with(before.trim_end_matches("]\n")), "{after}");
    assert_eq!(after.matches("rust = true").count(), 1, "{after}");
    // A row without the key that lunar would write is found.
    write(
        &fixture.index,
        "derived/lunar.toml",
        &after.replacen("    rust = true,\n", "", 1),
    );
    let report = fixture.check(None, &["lunar"]);
    assert_one(
        &report.problems,
        "E-INDEX-RELEASE",
        "derived/lunar.toml",
        "release v0.2.0: the row is not what lunar reads at commit",
    );
    assert!(
        report.problems[0]
            .message
            .ends_with("(rust); remove the row and run `lunar index bless lunar`"),
        "{:?}",
        report.problems
    );
}

#[test]
fn another_repository_with_features_keeps_to_its_namespace() {
    let mut fixture = Fixture::new("kit-refused");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let root = |namespace: &str, extra: &str| kit_root("acme-kit", namespace, extra);
    let cases: Vec<(&str, Files, &str)> = vec![
        (
            "multi",
            kit_files(&[
                (
                    "vendor.toml",
                    &root("acme/x", "plugins = [\"tools/gen\"]\n"),
                ),
                ("acme/sub/vendor.toml", ""),
            ]),
            "namespace \"acme/x\" must be one top-level name",
        ),
        (
            "empty",
            kit_files(&[
                ("vendor.toml", &root("", "plugins = [\"tools/gen\"]\n")),
                ("acme/sub/vendor.toml", ""),
            ]),
            "namespace \"\" belongs to the lunar vendor",
        ),
        (
            "feature-out",
            kit_files(&[("other/f/manifest.toml", "title = \"F\"\n")]),
            "other/f/manifest.toml: definition directory other/f of repository acme-kit is not below its root namespace acme/",
        ),
        (
            "root-definition",
            kit_files(&[("group.toml", "title = \"G\"\n")]),
            "group.toml: definition directory \"\" (the repository root) of repository acme-kit is not below its root namespace acme/",
        ),
        (
            "subsystem-out",
            kit_files(&[("drv/subsystem.toml", "title = \"D\"\n")]),
            "drv/subsystem.toml: definition directory drv of repository acme-kit",
        ),
        (
            "include-out",
            kit_files(&[("include/other/x.h", "/* x */\n")]),
            "include path include/other/x.h of repository acme-kit lies outside include/acme/",
        ),
        (
            "include-plain",
            kit_files(&[("include/acme/a\\b.h", "/* x */\n")]),
            "path \"include/acme/a\\\\b.h\" of the release has a backslash",
        ),
        (
            "member-out",
            kit_files(&[
                (
                    "vendor.toml",
                    &root(
                        "acme",
                        "members = [\"acme/sub\", \"other/m\"]\nplugins = [\"tools/gen\"]\n",
                    ),
                ),
                ("other/m/vendor.toml", &kit_member("acme-m", "other/m")),
            ]),
            "members entry other/m lies outside acme/",
        ),
        (
            "member-in-feature",
            kit_files(&[
                (
                    "vendor.toml",
                    &root(
                        "acme",
                        "members = [\"acme/sub\", \"acme/drv/x/m\"]\nplugins = [\"tools/gen\"]\n",
                    ),
                ),
                (
                    "acme/drv/x/m/vendor.toml",
                    &kit_member("acme-m", "acme/drv/x/m"),
                ),
            ]),
            "members entry acme/drv/x/m is the feature acme/drv/x or lies inside it",
        ),
        (
            "unlisted",
            kit_files(&[(
                "acme/other/vendor.toml",
                &kit_member("acme-o", "acme/other"),
            )]),
            "vendor.toml in acme/other, which members of the root vendor.toml does not list",
        ),
    ];
    for (tag, files, text) in &cases {
        kit.release(tag, files);
        let blessed = bless_alone(&fixture, "acme-kit", KIT_URL, tag);
        assert!(blessed.written.is_empty(), "{tag}: {blessed:?}");
        assert_eq!(blessed.problems.len(), 1, "{tag}: {:?}", blessed.problems);
        assert_one(
            &blessed.problems,
            "E-INDEX-RELEASE",
            "vendors/acme-kit.toml",
            text,
        );
    }
    // The client reads the requires of a fetched release by the same
    // rules.
    let fetched = super::fetch::fetch_release(
        &fixture.tmp,
        fixture.remotes.transport(KIT_URL),
        "unlisted",
        fixture.remotes.fetch_bytes(),
        super::fetch::History::Shallow,
    )
    .unwrap();
    let refused = super::derive::declared_requires(&fetched).unwrap_err();
    assert!(
        refused.len() == 1 && refused[0].contains("acme/other"),
        "{refused:?}"
    );
    drop(fetched);
    // The unchanged files pass, so each case is its one change.
    kit.release("good", &kit_files(&[]));
    let blessed = bless_alone(&fixture, "acme-kit", KIT_URL, "good");
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
}

#[test]
fn entries_share_no_root_namespace_and_no_member_id() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-unique");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    kit.release("v1", &kit_files(&[]));
    fixture.entry("acme-kit", KIT_URL, &[("v1", None)]);
    let two_url = "https://github.com/someone/acme-two";
    let two = fixture.remote(two_url, "acme-two");
    two.release(
        "v1",
        &[("vendor.toml".to_string(), kit_root("acme-two", "acme", ""))],
    );
    fixture.entry("acme-two", two_url, &[("v1", None)]);
    let beta_url = "https://github.com/someone/beta";
    let beta = fixture.remote(beta_url, "beta");
    beta.release(
        "v1",
        &[
            (
                "vendor.toml".to_string(),
                kit_root("beta", "beta", "members = [\"beta/sub\"]\n"),
            ),
            (
                "beta/sub/vendor.toml".to_string(),
                kit_member("acme-sub", "beta/sub"),
            ),
        ],
    );
    fixture.entry("beta", beta_url, &[("v1", None)]);
    let blessed = fixture.bless(&[]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let expect = |report: &CheckReport| {
        assert_eq!(report.problems.len(), 2, "{:?}", report.problems);
        assert_one(
            &report.problems,
            "E-INDEX",
            "derived/acme-two.toml",
            "release v1: namespace \"acme\" is the root namespace of entry acme-kit too",
        );
        assert_one(
            &report.problems,
            "E-INDEX",
            "derived/beta.toml",
            "release v1: member acme-sub is also a member of entry acme-kit (release v1)",
        );
    };
    expect(&fixture.check(None, &[]));
    // Yanking every release of an entry frees neither.
    fixture.entry("acme-kit", KIT_URL, &[("v1", Some("withdrawn"))]);
    expect(&fixture.check(None, &[]));
    // A later release of kind plugins keeps the namespace with the entry;
    // its members are free to move.
    kit.release(
        "v2",
        &[(
            "vendor.toml".to_string(),
            PLUGINS_ROOT
                .replace("\"lunar-plugins\"", "\"acme-kit\"")
                .replace("plugins = [\"tools/hello\"]\n", ""),
        )],
    );
    fixture.entry("acme-kit", KIT_URL, &[("v1", None), ("v2", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let report = fixture.check(None, &[]);
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/acme-two.toml",
        "release v1: namespace \"acme\" is the root namespace of entry acme-kit too",
    );
}

#[test]
fn the_root_namespace_of_an_entry_stays() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-frozen");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    kit.release("v1", &kit_files(&[]));
    fixture.entry("acme-kit", KIT_URL, &[("v1", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let base = fixture.commit_index();
    kit.release(
        "v2",
        &[("vendor.toml".to_string(), kit_root("acme-kit", "kit", ""))],
    );
    fixture.entry("acme-kit", KIT_URL, &[("v1", None), ("v2", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let text = "release v2: namespace \"kit\" is not \"acme\", the namespace of release v1";
    for report in [fixture.check(Some(&base), &[]), fixture.check(None, &[])] {
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
        assert_one(&report.problems, "E-INDEX", "derived/acme-kit.toml", text);
    }
}

#[test]
fn a_reserved_id_holds_for_a_repository_with_features() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-reserved");
    let url = "https://github.com/someone/lunar-acme";
    let remote = fixture.remote(url, "lunar-acme");
    remote.release(
        "v1",
        &[(
            "vendor.toml".to_string(),
            kit_root("lunar-acme", "lunar_acme", ""),
        )],
    );
    fixture.entry("lunar-acme", url, &[("v1", None)]);
    let report = fixture.check(None, &["lunar-acme"]);
    assert!(report.checked.is_empty(), "{report:?}");
    assert_one(
        &report.problems,
        "E-INDEX",
        "vendors/lunar-acme.toml",
        "id lunar-acme is reserved by index.toml for URLs that start with https://github.com/lunar-example/",
    );
    let blessed = fixture.bless(&["lunar-acme"]);
    assert!(blessed.written.is_empty(), "{blessed:?}");
}

#[test]
fn the_rust_key_is_written_only_as_bless_writes_it() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-format");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    kit.release("v1", &kit_files(&[("acme/drv/x/src/lib.rs", "")]));
    fixture.entry("acme-kit", KIT_URL, &[("v1", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let derived = fixture.derived("acme-kit");
    let namespace = "    namespace = \"acme\",\n";
    assert!(derived.contains(namespace), "{derived}");
    write(
        &fixture.index,
        "derived/acme-kit.toml",
        &derived.replacen(namespace, &format!("{namespace}    rust = false,\n"), 1),
    );
    let plugins = fixture.derived("lunar-plugins");
    let kind = "    kind = \"plugins\",\n";
    assert!(plugins.contains(kind), "{plugins}");
    write(
        &fixture.index,
        "derived/lunar-plugins.toml",
        &plugins.replacen(kind, &format!("{kind}    rust = true,\n"), 1),
    );
    let report = fixture.check(None, &[]);
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/acme-kit.toml",
        "edited by hand",
    );
    assert_one(
        &report.problems,
        "E-INDEX",
        "derived/lunar-plugins.toml",
        "release v0.1.0: branches, members and rust are for kind features only",
    );
}

/// The derived row of acme-kit at `tag`, released from `files`, or the
/// messages of the problems that refuse it.
fn bless_kit(fixture: &Fixture, tag: &str) -> Result<String, Vec<String>> {
    let blessed = bless_alone(fixture, "acme-kit", KIT_URL, tag);
    if blessed.problems.is_empty() {
        Ok(fixture.derived("acme-kit"))
    } else {
        assert!(blessed.written.is_empty(), "{tag}: {blessed:?}");
        Err(blessed.problems.iter().map(|p| p.message.clone()).collect())
    }
}

/// Asserts that `result` refuses the release with one problem holding
/// `text`.
fn assert_refused(tag: &str, result: Result<String, Vec<String>>, text: &str) {
    match result {
        Err(messages) => assert!(
            messages.len() == 1 && messages[0].contains(text),
            "{tag}: {text:?} in {messages:#?}"
        ),
        Ok(derived) => panic!("{tag}: blessed\n{derived}"),
    }
}

#[test]
fn data_directories_are_the_plugins_scope_and_hold_no_feature() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-data");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    // The root plugin gen owns gendata/; acme-sub requires only lunar, so
    // acme/sub/gendata/ is no data directory and its feature counts.
    kit.release(
        "scope",
        &kit_files(&[
            ("acme/drv/x/src/lib.rs", ""),
            ("acme/sub/gendata/w/manifest.toml", "title = \"W\"\n"),
            ("acme/sub/gendata/w/a.rs", "// w\n"),
        ]),
    );
    let derived = bless_kit(&fixture, "scope").unwrap();
    assert!(derived.contains("rust = true"), "{derived}");
    // A feature in a data directory is refused, as a project refuses it.
    kit.release(
        "root",
        &kit_files(&[("gendata/z/manifest.toml", "title = \"Z\"\n")]),
    );
    assert_refused(
        "root",
        bless_kit(&fixture, "root"),
        "gendata/z/manifest.toml: gendata/ is a data directory of plugin gen (vendor acme-kit) and holds the feature gendata/z",
    );
    // Each manifest counts, also two in one data directory.
    kit.release(
        "two",
        &kit_files(&[
            ("gendata/y/manifest.toml", "title = \"Y\"\n"),
            ("gendata/z/manifest.toml", "title = \"Z\"\n"),
        ]),
    );
    assert_refused(
        "two",
        bless_kit(&fixture, "two"),
        "gendata/y/manifest.toml (and 1 more such paths): gendata/ is a data directory",
    );
    kit.release(
        "at",
        &kit_files(&[("gendata/manifest.toml", "title = \"G\"\n")]),
    );
    assert_refused(
        "at",
        bless_kit(&fixture, "at"),
        "and holds the feature gendata;",
    );
    // A member that requires the plugin's vendor holds its data too.
    let requiring = kit_member("acme-sub", "acme/sub").replace(
        "requires = [\"lunar\"]",
        "requires = [\"lunar\", \"acme-kit\"]",
    );
    kit.release(
        "member",
        &kit_files(&[
            ("acme/sub/vendor.toml", &requiring),
            ("acme/sub/gendata/w/manifest.toml", "title = \"W\"\n"),
        ]),
    );
    assert_refused(
        "member",
        bless_kit(&fixture, "member"),
        "acme/sub/gendata/ is a data directory of plugin gen (vendor acme-kit) and holds the feature acme/sub/gendata/w",
    );
}

#[test]
fn a_plugin_in_a_skipped_directory_gives_no_data_directory() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-skip");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    // A project's feature index does not see tools/gen/plugin.toml, so
    // acme/ is no data directory there and acme/drv/x stays a feature.
    let root = kit_root(
        "acme-kit",
        "acme",
        "skip = [\"tools\"]\nmembers = [\"acme/sub\"]\nplugins = [\"tools/gen\"]\n",
    );
    kit.release(
        "skipped",
        &kit_files(&[
            ("vendor.toml", &root),
            (
                "tools/gen/plugin.toml",
                &plugin("gen", "hooks = [\"plan\"]\ndata = [\"acme\"]\n"),
            ),
        ]),
    );
    let derived = bless_kit(&fixture, "skipped").unwrap();
    assert!(derived.contains("\"acme\","), "{derived}");
}

#[test]
fn odd_names_and_definitions_that_are_not_files_are_refused() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-modes");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let blob = |text: &str| git_input(&kit.work, &["hash-object", "-w", "--stdin"], text);
    let manifest = blob("title = \"Z\"\n");
    let target = blob("../x/manifest.toml");
    let files = kit_files(&[("acme/drv/z/a.c", "/* z */\n")]);
    kit.release("base", &files);
    let base = git(&kit.work, &["rev-parse", "HEAD"]);
    let cases = [
        (
            "link",
            vec![format!("120000 blob {target}\tmanifest.toml")],
            "acme/drv/z/manifest.toml: the definition file is a symbolic link or a submodule (mode 120000)",
        ),
        (
            "submodule",
            vec![format!("160000 commit {base}\tsubsystem.toml")],
            "acme/drv/z/subsystem.toml: the definition file is a symbolic link or a submodule (mode 160000)",
        ),
    ];
    for (tag, lines, text) in cases {
        kit.release_with(tag, &files, &[("acme/drv/z", lines)]);
        assert_refused(tag, bless_kit(&fixture, tag), text);
    }
    // A name that git's own checks refuse, wherever it is.
    let inner = git_input(
        &kit.work,
        &["mktree"],
        &format!("100644 blob {manifest}\tmanifest.toml\n"),
    );
    kit.release_with(
        "dots",
        &files,
        &[("acme/drv", vec![format!("040000 tree {inner}\t..")])],
    );
    assert_refused(
        "dots",
        bless_kit(&fixture, "dots"),
        "path \"acme/drv/../manifest.toml\" of the release has a backslash or a name that is empty, . or ..",
    );
    // A link named *.rs in a feature counts for rust, as a project lists
    // it whatever its mode.
    let rust_link = vec![format!("120000 blob {target}\tlink.rs")];
    kit.release_with(
        "rust-link",
        &kit_files(&[("acme/drv/x/src/lib.rs", "")]),
        &[("acme/drv/x", rust_link)],
    );
    let derived = bless_kit(&fixture, "rust-link").unwrap();
    assert!(derived.contains("rust = true"), "{derived}");
}

#[test]
fn files_a_project_reads_at_a_feature_root_are_regular_files() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-feature-files");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let base = kit.release("base", &kit_files(&[]));
    let files = kit_files(&[("acme/drv/z/manifest.toml", "title = \"Z\"\n")]);
    // At the root of the feature acme/drv/z, build.toml is a submodule.
    let at_root = vec![format!("160000 commit {base}\tbuild.toml")];
    kit.release_with("root", &files, &[("acme/drv/z", at_root)]);
    assert_refused(
        "root",
        bless_kit(&fixture, "root"),
        "acme/drv/z/build.toml: the feature file is a symbolic link or a submodule (mode 160000)",
    );
    // The same names elsewhere are any other file: in a subsystem
    // directory and below a feature root.
    kit.release_with(
        "elsewhere",
        &files,
        &[
            ("acme/drv", vec![format!("160000 commit {base}\tREADME.md")]),
            (
                "acme/drv/x/src",
                vec![format!("160000 commit {base}\tconfig.toml")],
            ),
        ],
    );
    bless_kit(&fixture, "elsewhere").unwrap();
}

#[test]
fn paths_refused_by_one_rule_are_one_problem() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-summary");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let target = git_input(
        &kit.work,
        &["hash-object", "-w", "--stdin"],
        "../x/manifest.toml",
    );
    let files = kit_files(&[("acme/drv/z/a.c", "/* z */\n")]);
    let links = vec![
        format!("120000 blob {target}\tmanifest.toml"),
        format!("120000 blob {target}\tsubsystem.toml"),
    ];
    kit.release_with("links", &files, &[("acme/drv/z", links)]);
    assert_refused(
        "links",
        bless_kit(&fixture, "links"),
        "acme/drv/z/manifest.toml (and 1 more such paths): the definition file is a symbolic link",
    );
    kit.release(
        "include",
        &kit_files(&[
            ("include/other/a.h", "/* a */\n"),
            ("include/other/b.h", "/* b */\n"),
        ]),
    );
    assert_refused(
        "include",
        bless_kit(&fixture, "include"),
        "include path include/other/a.h (and 1 more such paths) of repository acme-kit lies outside include/acme/",
    );
}

/// Many sibling features, none with a Rust source: the row says so. The
/// test checks the result, not the running time.
#[test]
fn many_sibling_features_are_judged() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-many");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    let manifest = git_input(
        &kit.work,
        &["hash-object", "-w", "--stdin"],
        "title = \"F\"\n",
    );
    let feature = git_input(
        &kit.work,
        &["mktree"],
        &format!("100644 blob {manifest}\tmanifest.toml\n100644 blob {manifest}\tnote.txt\n"),
    );
    let lines: Vec<String> = (0..20_000)
        .map(|i| format!("040000 tree {feature}\tf{i}"))
        .collect();
    kit.release_with(
        "many",
        &kit_files(&[("acme/drv/x/src/lib.rs", "")]),
        &[("acme", lines)],
    );
    let derived = bless_kit(&fixture, "many").unwrap();
    assert!(!derived.contains("rust"), "{derived}");
}

#[test]
fn derived_namespaces_and_member_ids_have_only_their_characters() {
    let (mut fixture, _lunar, _plugins) = Fixture::official("kit-text");
    let kit = fixture.remote(KIT_URL, "acme-kit");
    kit.release("v1", &kit_files(&[]));
    fixture.entry("acme-kit", KIT_URL, &[("v1", None)]);
    let blessed = fixture.bless(&["acme-kit"]);
    assert!(blessed.problems.is_empty(), "{:?}", blessed.problems);
    let derived = fixture.derived("acme-kit");
    assert!(Derived::parse(&derived).is_ok(), "{derived}");
    let cases = [
        (
            "namespace = \"acme\",",
            "namespace = \"acme\\u001b[2J\",",
            "release v1: namespace \"acme\\u{1b}[2J\" must be lower-case letters",
        ),
        (
            "id = \"acme-sub\",",
            "id = \"Acme sub\",",
            "release v1: member ID \"Acme sub\" must be a vendor ID",
        ),
        (
            "namespace = \"acme/sub\",",
            "namespace = \"\",",
            "release v1: member namespace \"\" must be lower-case letters, digits, '_' and '/', not empty",
        ),
    ];
    for (from, to, text) in cases {
        assert!(derived.contains(from), "{from}: {derived}");
        let problems = Derived::parse(&derived.replacen(from, to, 1)).unwrap_err();
        assert!(
            problems.len() == 1 && problems[0].starts_with(text),
            "{text:?} in {problems:#?}"
        );
    }
}

#[test]
fn bless_refuses_a_row_that_the_index_would_refuse() {
    let mut fixture = Fixture::new("refused-row");
    let plugins = fixture.remote(PLUGINS_URL, "plugins");
    plugins.write("vendor.toml", PLUGINS_ROOT).write(
        "tools/hello/plugin.toml",
        &plugin("hello", "description = \"Says\\u001b[8m hello\"\n"),
    );
    let commit = plugins.commit("plugins");
    plugins.tag("v0.1.0", &commit);
    fixture.entry("lunar-plugins", PLUGINS_URL, &[("v0.1.0", None)]);
    let blessed = fixture.bless(&[]);
    assert_one(
        &blessed.problems,
        "E-INDEX-RELEASE",
        "vendors/lunar-plugins.toml",
        "release v0.1.0: plugin \"hello\": summary \"Says\\u{1b}[8m hello\" must be free text",
    );
    assert_eq!(blessed.problems.len(), 1, "{:?}", blessed.problems);
    assert!(blessed.written.is_empty() && blessed.added.is_empty());
    assert!(!fixture.index.join("derived/lunar-plugins.toml").exists());
}

#[test]
fn bless_refuses_a_derived_file_that_would_be_too_large() {
    let mut fixture = Fixture::new("large-file");
    let plugins = fixture.remote(PLUGINS_URL, "plugins");
    // Each vendor.toml is within the limit; two rows of it are not.
    let long = "a".repeat(MAX_FILE as usize * 3 / 5);
    plugins
        .write(
            "vendor.toml",
            &PLUGINS_ROOT.replace("Official lunar plugins", &long),
        )
        .write("tools/hello/plugin.toml", &plugin("hello", ""));
    let commit = plugins.commit("plugins");
    plugins.tag("v0.1.0", &commit);
    plugins.tag("v0.1.1", &commit);
    fixture.entry(
        "lunar-plugins",
        PLUGINS_URL,
        &[("v0.1.0", None), ("v0.1.1", None)],
    );
    let blessed = fixture.bless(&[]);
    let large = format!("derived/lunar-plugins.toml would be larger than {MAX_FILE} bytes");
    for tag in ["v0.1.0", "v0.1.1"] {
        assert_one(
            &blessed.problems,
            "E-INDEX-RELEASE",
            "vendors/lunar-plugins.toml",
            &format!("release {tag}: {large}"),
        );
    }
    assert_eq!(blessed.problems.len(), 2, "{:?}", blessed.problems);
    assert!(blessed.written.is_empty() && blessed.added.is_empty());
    assert!(!fixture.index.join("derived/lunar-plugins.toml").exists());
}
