// SPDX-License-Identifier: Apache-2.0
//! `lunar tool install`, `lunar tool list` and the hand-over to an
//! installed lunar.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const OFFICIAL: &str = lunar_core::tool::OFFICIAL_URL;
/// A pin that is no lunar this test builds.
const FAKE: &str = "1111111111111111111111111111111111111111";

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn tmp(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("tool-tests")
        .join(name)
}

fn fresh(name: &str) -> PathBuf {
    let dir = tmp(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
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

/// A project, its LUNAR_HOME and its record directory (XDG_DATA_HOME).
struct Setup {
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
}

impl Setup {
    fn new(name: &str, pin: &str) -> Self {
        let base = fresh(name);
        let root = base.join("project");
        let fixture = workspace().join("tests/fixtures/project");
        fs::create_dir_all(&root).unwrap();
        for file in ["lunar.toml", "toolchains.toml", "trust.toml"] {
            fs::copy(fixture.join(file), root.join(file)).unwrap();
        }
        for dir in ["sources", "profiles", "releases", "boards"] {
            copy_dir(&fixture.join(dir), &root.join(dir));
        }
        let setup = Self {
            root: root.canonicalize().unwrap(),
            home: base.join("home"),
            data: base.join("data"),
        };
        setup.pin(pin, None);
        setup
    }

    fn pin(&self, commit: &str, url: Option<&str>) {
        let url = url.map_or(String::new(), |url| format!("url = \"{url}\"\n"));
        fs::write(
            self.root.join("lunar.lock"),
            format!("version = 4\n[lunar]\nversion = \"0.0.9\"\ncommit = \"{commit}\"\n{url}"),
        )
        .unwrap();
    }

    fn lunar(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lunar"));
        command
            .current_dir(&self.root)
            .env("XDG_DATA_HOME", &self.data)
            .env("LUNAR_HOME", &self.home)
            .env_remove("LUNAR_DELEGATED");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.lunar().args(args).output().unwrap()
    }

    fn binary(&self, commit: &str) -> PathBuf {
        self.root.join(".lunar/tool").join(commit).join("bin/lunar")
    }

    /// Puts a copy of `program` where `lunar tool install` puts the lunar
    /// at `commit` and, when `record` is set, records it as an install
    /// would.
    fn plant(&self, program: &Path, commit: &str, record: bool) {
        let binary = self.binary(commit);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy(program, &binary).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        if record {
            self.record(commit, &binary, &sha256(&binary));
        }
    }

    fn record(&self, commit: &str, binary: &Path, sha256: &str) {
        self.record_from(commit, binary, sha256, &normalized(OFFICIAL));
    }

    /// [`Setup::record`] of a lunar built from the repository `url`
    /// (normalized).
    fn record_from(&self, commit: &str, binary: &Path, sha256: &str, url: &str) {
        let dir = self.data.join("lunar");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("installed.toml.lock"), "").unwrap();
        fs::write(
            dir.join("installed.toml"),
            format!(
                "schema = 1\ninstalls = [\n  {{ binary = \"{}\", commit = \"{commit}\", project = \"{}\", sha256 = \"{sha256}\", url = \"{url}\" }},\n]\n",
                binary.display(),
                self.root.display()
            ),
        )
        .unwrap();
        for file in ["installed.toml", "installed.toml.lock"] {
            fs::set_permissions(dir.join(file), fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

fn normalized(url: &str) -> String {
    lunar_core::config::trust::normalize(url).unwrap()
}

fn sha256(path: &Path) -> String {
    lunar_core::source::content::sha256_file(path).unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
}

/// The error document of `output`, checked for `code` and `exit_code`.
fn error(output: &Output, code: &str, exit_code: i32) -> serde_json::Value {
    assert_eq!(output.status.code(), Some(exit_code), "{output:?}");
    let value = json(output);
    assert_eq!(value["error"]["code"], code, "{value}");
    value["error"].clone()
}

#[test]
fn an_installed_pinned_lunar_takes_the_command_unchanged() {
    let setup = Setup::new("echo", FAKE);
    setup.plant(Path::new("/bin/echo"), FAKE, true);
    let output = setup.run(&["--json", "config", "show"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // echo prints what it was given: the arguments exactly as they came.
    assert_eq!(stdout(&output), "--json config show\n");
    assert_eq!(stderr(&output), "");

    // The exit code is the installed lunar's.
    setup.plant(Path::new("/bin/false"), FAKE, true);
    let output = setup.run(&["sources", "list"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stdout(&output), "");

    // --allow-tool-mismatch and `lock --tool` never hand over.
    let output = setup.run(&["--allow-tool-mismatch", "sources", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        stderr(&output).contains("(--allow-tool-mismatch)"),
        "{output:?}"
    );
    let output = setup.run(&["--json", "lock", "--tool"]);
    let document = json(&output);
    assert!(
        document["error"]["code"] == "lock.tool_unpinnable" || document["changed"] == true,
        "{document}"
    );
}

#[test]
fn a_binary_that_differs_from_its_record_or_has_none_never_runs() {
    let setup = Setup::new("refused", FAKE);
    setup.plant(Path::new("/bin/echo"), FAKE, true);
    let binary = setup.binary(FAKE);

    // One byte changed after the install.
    let mut bytes = fs::read(&binary).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&binary, &bytes).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    let err = error(&output, "lock.tool_mismatch", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains("is not the one `lunar tool install` recorded")
            && message.contains("its SHA-256 is"),
        "{message}"
    );
    assert_eq!(
        err["next"],
        serde_json::json!(["lunar tool install", "lunar lock --tool"])
    );

    // A binary put into the project without an install: no record, so the
    // pin check stops the command as before.
    setup.plant(Path::new("/bin/echo"), FAKE, false);
    fs::remove_dir_all(setup.data.join("lunar")).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    let err = error(&output, "lock.tool_mismatch", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains(&format!("the lock pins 0.0.9 at {FAKE}")),
        "{err}"
    );

    // A record of another path.
    let elsewhere = setup.root.join("elsewhere");
    fs::copy(&binary, &elsewhere).unwrap();
    setup.record(FAKE, &elsewhere, &sha256(&elsewhere));
    let output = setup.run(&["--json", "config", "show"]);
    let err = error(&output, "lock.tool_mismatch", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("the record names"),
        "{err}"
    );

    // A directory on the way that others may write.
    setup.record(FAKE, &binary, &sha256(&binary));
    let bin = binary.parent().unwrap();
    fs::set_permissions(bin, fs::Permissions::from_mode(0o777)).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    let err = error(&output, "lock.tool_mismatch", 4);
    assert!(
        err["message"].as_str().unwrap().contains("may write it"),
        "{err}"
    );
    fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();

    // A link in place of a directory.
    let commit_dir = setup.root.join(".lunar/tool").join(FAKE);
    let moved = setup.root.join(".lunar/tool/moved");
    fs::rename(&commit_dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &commit_dir).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    fs::remove_file(&commit_dir).unwrap();
    fs::rename(&moved, &commit_dir).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    assert_eq!(stdout(&output), "--json config show\n", "{output:?}");
}

#[test]
fn a_record_that_others_may_change_or_inside_the_project_is_not_used() {
    let setup = Setup::new("record", FAKE);
    setup.plant(Path::new("/bin/echo"), FAKE, true);
    let dir = setup.data.join("lunar");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    assert!(
        stderr(&output).contains("the record of installed lunars cannot be used"),
        "{output:?}"
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        dir.join("installed.toml"),
        fs::Permissions::from_mode(0o622),
    )
    .unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    fs::set_permissions(
        dir.join("installed.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    // XDG_DATA_HOME inside the project: whatever is there was not written
    // by an install of lunar's user.
    let inside = Setup {
        data: setup.root.join("data"),
        root: setup.root.clone(),
        home: setup.home.clone(),
    };
    inside.record(FAKE, &setup.binary(FAKE), &sha256(&setup.binary(FAKE)));
    let output = inside.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    assert!(
        stderr(&output).contains("is inside the project"),
        "{output:?}"
    );
}

#[test]
fn a_lunar_of_another_repository_or_of_a_fork_without_host_never_runs() {
    let setup = Setup::new("fork", FAKE);
    let fork = "https://github.com/Fork/lunarkernel_build";
    setup.plant(Path::new("/bin/echo"), FAKE, false);
    let binary = setup.binary(FAKE);
    let digest = sha256(&binary);

    // Built from a fork, but the lock pins lunar's own repository (a lock
    // whose url was edited back): not the pinned lunar.
    setup.record_from(FAKE, &binary, &digest, &normalized(fork));
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);

    // The lock pins the fork, which trust.toml does not list: not started,
    // whatever the record says.
    setup.pin(FAKE, Some(fork));
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    assert!(
        stderr(&output).contains(&format!(
            "the pinned build repository {} is not in trust.toml",
            normalized(fork)
        )),
        "{output:?}"
    );

    // At plugins = "host" it runs; lowered to "network" (a revoked
    // confirmation) it no longer does.
    let trust = fs::read_to_string(setup.root.join("trust.toml")).unwrap();
    let with = |level: &str| {
        trust.replacen(
            "trusted = [\n",
            &format!(
                "trusted = [\n  {{ url = \"{}\", plugins = \"{level}\" }},\n\n",
                normalized(fork)
            ),
            1,
        )
    };
    fs::write(setup.root.join("trust.toml"), with("host")).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    assert_eq!(stdout(&output), "--json config show\n", "{output:?}");
    fs::write(setup.root.join("trust.toml"), with("network")).unwrap();
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
    assert!(
        stderr(&output).contains("at plugins = \"network\", not \"host\""),
        "{output:?}"
    );

    // The fork pinned and trusted, but the record names lunar's own
    // repository: not the pinned lunar either.
    fs::write(setup.root.join("trust.toml"), with("host")).unwrap();
    setup.record(FAKE, &binary, &digest);
    let output = setup.run(&["--json", "config", "show"]);
    error(&output, "lock.tool_mismatch", 4);
}

#[test]
fn a_handed_over_lunar_never_hands_over_again() {
    let setup = Setup::new("twice", FAKE);
    // A copy of this lunar as the pinned one: it is not the pinned commit
    // either, so it must stop rather than hand over to itself.
    setup.plant(Path::new(env!("CARGO_BIN_EXE_lunar")), FAKE, true);
    let output = setup.run(&["--json", "sources", "list"]);
    let err = error(&output, "lock.tool_mismatch", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "another lunar handed this command over (LUNAR_DELEGATED={FAKE})"
        )) && message.contains(&format!("the lock pins 0.0.9 at {FAKE}")),
        "{message}"
    );

    // Started as a handed-over lunar, it runs only what the lock pins.
    fs::remove_file(setup.root.join("lunar.lock")).unwrap();
    let output = setup
        .lunar()
        .env("LUNAR_DELEGATED", FAKE)
        .args(["--json", "sources", "list"])
        .output()
        .unwrap();
    let err = error(&output, "lock.tool_mismatch", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("the lock pins no lunar"),
        "{err}"
    );
}

#[test]
fn tool_list_shows_what_is_installed_and_whether_it_still_matches() {
    let setup = Setup::new("list", FAKE);
    let output = setup.run(&["--json", "tool", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json(&output)["installs"], serde_json::json!([]));
    setup.plant(Path::new("/bin/echo"), FAKE, true);
    let other = "2222222222222222222222222222222222222222";
    setup.plant(Path::new("/bin/echo"), other, false);
    let output = setup.run(&["--json", "tool", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let installs = json(&output)["installs"].clone();
    assert_eq!(installs[0]["commit"], FAKE, "{installs}");
    assert_eq!(installs[0]["pinned"], true);
    assert_eq!(installs[0]["recorded"], true);
    assert_eq!(installs[0]["verified"], true);
    assert_eq!(installs[0]["url"], normalized(OFFICIAL));
    assert_eq!(installs[1]["commit"], other);
    assert_eq!(installs[1]["pinned"], false);
    assert_eq!(installs[1]["recorded"], false);
    assert_eq!(installs[1]["verified"], false);
    fs::write(setup.binary(FAKE), "changed").unwrap();
    let output = setup.run(&["tool", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(text.starts_with("COMMIT"), "{text}");
    assert!(text.contains("its SHA-256 is"), "{text}");
}

/// Where rustup keeps its toolchains, so that its `rustc` still works
/// with another HOME.
fn rustup_home() -> std::ffi::OsString {
    std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".rustup")
            .into_os_string()
    })
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.org")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.org")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A build repository whose `lunar` prints what it was started with and
/// exits 7 when an argument is `exit7`; its commit.
fn fake_build_repo(dir: &Path) -> String {
    fs::create_dir_all(dir.join("crates/cli/src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"lunar-cli\"\nversion = \"0.0.9\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/cli/Cargo.toml"),
        "[package]\nname = \"lunar-cli\"\nversion = \"0.0.9\"\nedition = \"2021\"\n\n[[bin]]\nname = \"lunar\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("crates/cli/src/main.rs"),
        r#"fn main() {
    let args: Vec<String> = std::env::args().collect();
    println!("argv0 {}", args[0]);
    println!("args {}", args[1..].join(" "));
    println!("delegated {}", std::env::var("LUNAR_DELEGATED").unwrap_or_default());
    eprintln!("fake lunar");
    std::process::exit(if args.iter().any(|a| a == "exit7") { 7 } else { 0 });
}
"#,
    )
    .unwrap();
    // A configuration of the repository that names a program for cargo to
    // run: an install never reads it.
    fs::create_dir_all(dir.join(".cargo")).unwrap();
    fs::write(
        dir.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"/nonexistent/repo-wrapper\"\n",
    )
    .unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "fake lunar"]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn tool_install_builds_the_pinned_commit_and_the_project_hands_over_to_it() {
    let base = fresh("install");
    let repo = base.join("build-repo");
    let commit = fake_build_repo(&repo);
    let setup = Setup::new("install/project", &commit);
    // Neither HOME nor the inherited cargo variables reach the build.
    let empty_home = base.join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();
    fs::set_permissions(&empty_home, fs::Permissions::from_mode(0o555)).unwrap();
    // The project's own cargo configuration is never read either.
    fs::create_dir_all(setup.root.join(".cargo")).unwrap();
    fs::write(
        setup.root.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"/nonexistent/project-wrapper\"\n",
    )
    .unwrap();
    let install = |setup: &Setup, args: &[&str]| {
        setup
            .lunar()
            .env("HOME", &empty_home)
            .env("RUSTUP_HOME", rustup_home())
            .env("RUSTC_WRAPPER", "/nonexistent/env-wrapper")
            .env("CARGO_TARGET_DIR", base.join("escaped-target"))
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", repo.display()),
            )
            .env("GIT_CONFIG_VALUE_0", OFFICIAL)
            .args(args)
            .output()
            .unwrap()
    };
    let output = install(&setup, &["--json", "tool", "install"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["commit"], commit.as_str());
    assert_eq!(document["url"], OFFICIAL);
    assert_eq!(document["pinned"], true);
    let binary = setup.binary(&commit);
    assert_eq!(document["binary"], binary.to_str().unwrap());
    assert_eq!(document["sha256"], sha256(&binary));
    assert!(stderr(&output).contains("Compiling lunar at"), "{output:?}");
    assert_eq!(fs::read_dir(&empty_home).unwrap().count(), 0);
    assert!(!base.join("escaped-target").exists());
    // Nothing of the install's working directory stays.
    let left: Vec<String> = fs::read_dir(setup.root.join(".lunar/tool"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, std::slice::from_ref(&commit));
    let record = fs::read_to_string(setup.data.join("lunar/installed.toml")).unwrap();
    assert!(
        record.contains(&format!("commit = \"{commit}\"")),
        "{record}"
    );
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&setup.data.join("lunar")), 0o700);
    assert_eq!(mode(&setup.data.join("lunar/installed.toml")), 0o600);

    // The project's commands now run there: argv, stdout, stderr, exit
    // code and LUNAR_DELEGATED.
    let output = setup.run(&["--json", "sources", "show", "exit7"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!(
            "argv0 {}\nargs --json sources show exit7\ndelegated {commit}\n",
            env!("CARGO_BIN_EXE_lunar")
        )
    );
    assert_eq!(stderr(&output), "fake lunar\n");

    // `tool list` sees it.
    let output = setup.run(&["--json", "tool", "list"]);
    let installs = json(&output)["installs"].clone();
    assert_eq!(installs[0]["verified"], true, "{installs}");

    // A commit on no branch or tag is not installed.
    fs::write(repo.join("dangling"), "x").unwrap();
    git(&repo, &["add", "dangling"]);
    git(&repo, &["commit", "-q", "-m", "dangling"]);
    let dangling = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let output = install(
        &setup,
        &["--json", "tool", "install", "--commit", &dangling],
    );
    let err = error(&output, "tool.install_failed", 1);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("is on no branch or tag"),
        "{err}"
    );
    assert!(!setup.root.join(".lunar/tool").join(&dangling).exists());

    // A fork needs trust.toml at plugins = "host".
    let fork = "https://example.com/org/lunar-fork";
    setup.pin(&commit, Some(fork));
    let forked = |setup: &Setup, args: &[&str]| {
        setup
            .lunar()
            .env("HOME", &empty_home)
            .env("RUSTUP_HOME", rustup_home())
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", repo.display()),
            )
            .env("GIT_CONFIG_VALUE_0", fork)
            .args(args)
            .output()
            .unwrap()
    };
    let output = forked(&setup, &["--json", "tool", "install"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert_eq!(
        err["next"],
        serde_json::json!(["lunar trust add 'example.com/org/lunar-fork' --plugins host"])
    );
    let output = setup.run(&["--json", "trust", "add", "example.com/org/lunar-fork"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = forked(&setup, &["--json", "tool", "install"]);
    error(&output, "trust.unconfirmed", 4);
    let output = setup.run(&[
        "--json",
        "trust",
        "add",
        "example.com/org/lunar-fork",
        "--plugins",
        "host",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = forked(&setup, &["--json", "tool", "install"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json(&output)["url"], fork);
    fs::set_permissions(&empty_home, fs::Permissions::from_mode(0o755)).unwrap();
}
