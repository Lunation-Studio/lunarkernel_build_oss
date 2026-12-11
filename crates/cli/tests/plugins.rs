// SPDX-License-Identifier: Apache-2.0
//! Plugin permissions: the bubblewrap sandbox of `sandbox` and `network`
//! plugins and the unisolated `host` plugins.
//!
//! The sandbox tests need bubblewrap (`bwrap` in PATH). Without it they
//! fail, unless `LUNAR_TEST_SKIP_SANDBOX=1` is set, which skips them with a
//! message on stderr.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn tmp(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("plugin-tests")
        .join(name)
}

fn fresh(name: &str) -> PathBuf {
    let dir = tmp(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Whether bubblewrap is there for the sandbox tests; without it the test
/// fails, or is skipped when `LUNAR_TEST_SKIP_SANDBOX=1`.
fn bwrap_or_skip(test: &str) -> bool {
    let found = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file()));
    if found {
        return true;
    }
    if std::env::var("LUNAR_TEST_SKIP_SANDBOX").as_deref() == Ok("1") {
        eprintln!("{test}: skipped: bwrap is not in PATH and LUNAR_TEST_SKIP_SANDBOX=1");
        return false;
    }
    panic!(
        "{test} tests the plugin sandbox and needs bubblewrap (bwrap in PATH); install it, or set \
         LUNAR_TEST_SKIP_SANDBOX=1 to skip the sandbox tests"
    );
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

fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A copy of the fixture project whose `[plugins] paths` is `plugins`, and
/// a home with one fake build `b1`.
struct Setup {
    root: PathBuf,
    home: PathBuf,
    plugins: PathBuf,
}

impl Setup {
    fn new(name: &str) -> Self {
        let base = fresh(name);
        let root = base.join("project");
        let fixture = workspace().join("tests/fixtures/project");
        fs::create_dir_all(&root).unwrap();
        for file in ["lunar.toml", "toolchains.toml"] {
            fs::copy(fixture.join(file), root.join(file)).unwrap();
        }
        // These tests raise the vendor's plugins level themselves; the
        // fixture's `sandbox` is for the hooks of vendor working trees.
        let trust = fs::read_to_string(fixture.join("trust.toml")).unwrap();
        fs::write(
            root.join("trust.toml"),
            trust.replace("    plugins = \"sandbox\",\n", ""),
        )
        .unwrap();
        for dir in ["sources", "profiles", "releases", "boards"] {
            copy_dir(&fixture.join(dir), &root.join(dir));
        }
        let plugins = base.join("plugins");
        fs::create_dir_all(&plugins).unwrap();
        let lunar_toml = fs::read_to_string(root.join("lunar.toml")).unwrap();
        fs::write(
            root.join("lunar.toml"),
            format!(
                "{lunar_toml}\n[plugins]\npaths = [\"{}\"]\n",
                plugins.display()
            ),
        )
        .unwrap();
        // The vendors' URLs are ssh URLs that this stand-in for ssh serves
        // from the directory next to the project (the official vendor's
        // from `vendor`), so that checking a locked commit against the main
        // branch of its URL reads the local repositories; and git reads no
        // configuration of the user running the tests.
        executable(
            &base.join("ssh"),
            &r#"#!/bin/sh
printf '%s\n' "$2" >> "BASE/ssh.log"
program=${2%% *}
path=$(printf '%s' "$2" | sed -e "s/^[^ ]* '\(.*\)'$/\1/" -e 's,^/,,' -e 's,\.git$,,')
case "$path" in
Lunation-Studio/lunarkernel_vendor_oss) path=vendor ;;
esac
exec git "${program#git-}" "BASE/$path"
"#
            .replace("BASE", &base.display().to_string()),
        );
        fs::write(base.join("gitconfig"), "").unwrap();
        let home = base.join("home");
        let dist = home.join("dist/b1");
        fs::create_dir_all(&dist).unwrap();
        fs::write(
            dist.join("build.json"),
            r#"{"profile": "gki-android14-6.1", "source": "android14-6.1", "kernel_release": "6.1.1-x",
"version": "2026.10.1", "features": [{"name": "core/info"}]}"#,
        )
        .unwrap();
        fs::write(dist.join("Image"), "image").unwrap();
        Self {
            root,
            home,
            plugins,
        }
    }

    /// Adds the plugin `name` with `permission` (none: the default) and the
    /// entry `run.sh`.
    fn plugin(&self, name: &str, permission: Option<&str>, script: &str) -> PathBuf {
        let dir = self.plugins.join(name);
        fs::create_dir_all(&dir).unwrap();
        let permission = permission.map_or(String::new(), |p| format!("permission = \"{p}\"\n"));
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\n{permission}schema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n"
            ),
        )
        .unwrap();
        executable(&dir.join("run.sh"), script);
        dir
    }

    fn lunar(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lunar"));
        command
            .arg("--project")
            .arg(&self.root)
            .arg("--home")
            .arg(&self.home)
            .env_remove("LUNAR_HOME")
            .env_remove("CI")
            .env_remove("LUNAR_WARN")
            .env_remove("LUNAR_ALLOW")
            .env_remove("LUNAR_DELEGATED")
            .env("XDG_DATA_HOME", self.home.join("no-installed-lunars"))
            .env("GIT_SSH_COMMAND", self.base().join("ssh"))
            .env("GIT_SSH_VARIANT", "simple")
            .env("GIT_CONFIG_GLOBAL", self.base().join("gitconfig"));
        command
    }

    /// The directory of the project, its vendors and the stand-in for ssh.
    fn base(&self) -> PathBuf {
        self.root.parent().unwrap().to_path_buf()
    }

    fn run(&self, command: &mut Command, args: &[&str]) -> Output {
        command
            .args(["--json", "plugin", "run"])
            .args(args)
            .output()
            .unwrap()
    }

    /// [`Setup::run`], but lunar is killed and the test fails when it has
    /// not exited within `limit`: a broken timeout fails the test instead
    /// of hanging it.
    fn run_within(&self, command: &mut Command, args: &[&str], limit: Duration) -> Output {
        let mut child = command
            .args(["--json", "plugin", "run"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let read = |mut pipe: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes);
                bytes
            })
        };
        let stdout = read(Box::new(child.stdout.take().unwrap()));
        let stderr = read(Box::new(child.stderr.take().unwrap()));
        let until = Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                panic!("lunar plugin run {args:?} did not exit within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        while !(stdout.is_finished() && stderr.is_finished()) {
            assert!(
                Instant::now() < until,
                "lunar plugin run {args:?} exited, but its output stayed open past {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Output {
            status,
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        }
    }

    fn dist(&self) -> PathBuf {
        self.home.join("dist/b1")
    }

    /// The cache of the project plugin `name`: the one directory below
    /// `plugin-cache/project/<key>/`.
    fn cache(&self, name: &str) -> PathBuf {
        let keys: Vec<_> = fs::read_dir(self.home.join("plugin-cache/project"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(keys.len(), 1, "{keys:?}");
        keys[0].join(name)
    }
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout is not one JSON document ({err}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn run_dir(setup: &Setup, plugin: &str, document: &serde_json::Value) -> PathBuf {
    setup
        .dist()
        .join("plugins")
        .join(plugin)
        .join(document["run"]["run_id"].as_str().unwrap())
}

/// The plugin of the isolation tests: it tries everything it should and
/// should not be able to do and writes `name=yes|no` lines to report.txt.
const PROBE: &str = r#"#!/bin/bash
cat > stdin.json
secret=$1 port=$2 lunar_home=$3 project=$4 real_home=$5 on_host=$6
dist=$(cd "$LUNAR_PLUGIN_OUT/../../.." && pwd)
plugin_dir=$(cd "$(dirname "$0")" && pwd)
check() {
  if (eval "$2") >/dev/null 2>&1; then echo "$1=yes"; else echo "$1=no"; fi
}
{
  check read_secret 'cat "$secret"'
  check see_secret_dir 'test -e "$(dirname "$secret")"'
  [ -n "$real_home" ] && check see_real_home 'test -e "$real_home"'
  check connect_local 'timeout 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$port"'
  check connect_internet 'timeout 5 bash -c "exec 3<>/dev/tcp/1.1.1.1/443"'
  check read_dist 'cat "$dist/build.json"'
  check write_dist 'echo x > "$dist/evil.txt"'
  check write_other_run 'mkdir -p "$dist/plugins/other" && echo x > "$dist/plugins/other/evil.txt"'
  check write_plugin_dir 'echo x > "$plugin_dir/evil.txt"'
  check write_run 'echo x > "$LUNAR_PLUGIN_OUT/ok.txt"'
  check write_cache 'echo x > "$LUNAR_PLUGIN_CACHE/ok.txt"'
  check see_lunar_home 'test -e "$lunar_home/secret-home-file"'
  check see_project 'test -e "$project/lunar.toml"'
  check read_resolv 'cat /etc/resolv.conf'
  check read_context 'cat "$LUNAR_PLUGIN_CONTEXT"'
  check env_home 'test -n "$HOME"'
  check env_secret 'test -n "$LUNAR_TEST_SECRET"'
  check env_ssh 'test -n "$SSH_AUTH_SOCK"'
  check env_extra 'test "$LUNAR_PLUGIN_EXTRA" = passed'
  check env_lang 'test "$LANG" = C.UTF-8'
  check capabilities 'grep -q "^CapEff:.*[1-9a-f]" /proc/self/status'
  check capabilities_read 'grep -q "^CapEff:" /proc/self/status'
  check proc_mounted 'test -r /proc/self/status'
  check own_userns 'test "$(wc -l < /proc/self/uid_map)" = 1 && ! grep -q 4294967295 /proc/self/uid_map'
  check nested_userns 'unshare -U true'
  # What would change the host when the probe runs there (on_host set).
  if [ -z "$on_host" ]; then
    check tmp_writable 'echo x > /tmp/x && test "$(cat /tmp/x)" = x'
    check write_sysctl 'v=$(cat /proc/sys/kernel/core_uses_pid) && printf %s "$v" > /proc/sys/kernel/core_uses_pid'
    check make_setuid 'cp /usr/bin/true "$LUNAR_PLUGIN_OUT/suid" && chmod 4755 "$LUNAR_PLUGIN_OUT/suid" && cp /usr/bin/true "$LUNAR_PLUGIN_CACHE/suid" && chmod 4755 "$LUNAR_PLUGIN_CACHE/suid"'
  fi
} > report.txt
cat > result.json <<JSON
{"schema_version": 1, "plugin": "probe", "plugin_version": "1", "build_id": "b1",
 "status": "passed", "summary": "probe", "checks": [], "metrics": [], "artifacts": ["report.txt"],
 "notes": []}
JSON
"#;

/// A path of the real home directory that the sandbox must not show: the
/// home itself, unless the binds lie below it, as on a CI runner, which
/// checks out into `$HOME/work`. bubblewrap makes every parent of a bound
/// path, empty but for the way down to it, so then the home exists inside
/// and the path is one of its entries that leads to no bind. `None` when
/// there is no such entry (or the home is `/`).
fn hidden_in_real_home(setup: &Setup) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/root".into()));
    let home = home.canonicalize().unwrap_or(home);
    if home == Path::new("/") {
        return None;
    }
    let binds = [
        setup.root.clone(),
        setup.home.clone(),
        PathBuf::from(env!("CARGO_BIN_EXE_lunar")),
    ]
    .map(|bind| bind.canonicalize().unwrap_or(bind));
    if !binds.iter().any(|bind| bind.starts_with(&home)) {
        return Some(home);
    }
    fs::read_dir(&home)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| !binds.iter().any(|bind| bind.starts_with(path)))
}

/// Runs the probe plugin with `permission` and returns run.json and the
/// report.
fn probe(setup: &Setup, permission: Option<&str>) -> (serde_json::Value, Vec<String>) {
    setup.plugin("probe", permission, PROBE);
    let fake_home = setup.root.parent().unwrap().join("fake-home");
    fs::create_dir_all(fake_home.join(".ssh")).unwrap();
    let secret = fake_home.join(".ssh/id_test");
    fs::write(&secret, "secret key").unwrap();
    fs::write(setup.home.join("secret-home-file"), "other LUNAR_HOME data").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let hidden = hidden_in_real_home(setup).unwrap_or_default();
    let mut command = setup.lunar();
    command
        .env("HOME", &fake_home)
        .env("SSH_AUTH_SOCK", fake_home.join("agent.sock"))
        .env("LUNAR_TEST_SECRET", "do not pass")
        .env("LUNAR_PLUGIN_EXTRA", "passed")
        .env("LANG", "C.UTF-8");
    let output = setup.run(
        &mut command,
        &[
            "probe",
            "b1",
            "--",
            secret.to_str().unwrap(),
            &port,
            setup.home.to_str().unwrap(),
            setup.root.to_str().unwrap(),
            hidden.to_str().unwrap(),
            if permission == Some("host") {
                "on-host"
            } else {
                ""
            },
        ],
    );
    drop(listener);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document = json(&output);
    let report = fs::read_to_string(run_dir(setup, "probe", &document).join("report.txt")).unwrap();
    (
        document["run"].clone(),
        report.lines().map(str::to_string).collect(),
    )
}

/// The files the probe made setuid inside the sandbox lost the bit.
fn assert_no_set_id(setup: &Setup, run: &serde_json::Value) {
    let run_dir = setup
        .dist()
        .join("plugins/probe")
        .join(run["run_id"].as_str().unwrap());
    for file in [run_dir.join("suid"), setup.cache("probe").join("suid")] {
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o6000, 0, "{}: {mode:o}", file.display());
    }
}

/// Whether the bwrap in PATH knows `--disable-userns` (0.8 and later).
/// lunar passes it when it does; with an older bwrap, whether a nested
/// user namespace works is up to the host, so the isolation tests check
/// it only when the option is there.
fn bwrap_disables_userns() -> bool {
    Command::new("bwrap")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "true",
        ])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// `expected` with `nested_userns=no` when bwrap blocks nesting.
fn with_nesting<'a>(expected: &[(&'a str, bool)]) -> Vec<(&'a str, bool)> {
    let mut expected = expected.to_vec();
    if bwrap_disables_userns() {
        expected.push(("nested_userns", false));
    }
    expected
}

fn assert_report(report: &[String], expected: &[(&str, bool)]) {
    for (name, yes) in expected {
        let line = format!("{name}={}", if *yes { "yes" } else { "no" });
        assert!(report.contains(&line), "expected {line} in {report:#?}");
    }
}

#[test]
fn a_sandboxed_plugin_sees_and_writes_only_what_it_is_given() {
    if !bwrap_or_skip("a_sandboxed_plugin_sees_and_writes_only_what_it_is_given") {
        return;
    }
    let setup = Setup::new("sandbox");
    // No permission in plugin.toml: sandbox.
    let (run, report) = probe(&setup, None);
    assert_eq!(run["permission"], "sandbox");
    assert_eq!(run["isolation"], "sandbox");
    assert_eq!(run["from"], "project");
    if hidden_in_real_home(&setup).is_some() {
        assert_report(&report, &[("see_real_home", false)]);
    } else {
        eprintln!("no entry of the real home to look for in the sandbox: not checked");
    }
    assert_report(
        &report,
        &with_nesting(&[
            // Outside the binds nothing exists, not even as an unreadable
            // path; only the parents of the binds, empty but for the way
            // down.
            ("read_secret", false),
            ("see_secret_dir", false),
            ("see_lunar_home", false),
            ("see_project", false),
            // No network, not even the host's loopback.
            ("connect_local", false),
            ("connect_internet", false),
            ("read_resolv", false),
            // The build and the plugin are read-only, the run directory and the cache writable.
            ("read_dist", true),
            ("write_dist", false),
            ("write_other_run", false),
            ("write_plugin_dir", false),
            ("write_run", true),
            ("write_cache", true),
            ("read_context", true),
            // Only PATH, LANG and LUNAR_PLUGIN_* reach the entry.
            ("env_home", false),
            ("env_secret", false),
            ("env_ssh", false),
            ("env_extra", true),
            ("env_lang", true),
            // No capabilities, read from a /proc of its own; a /tmp of its own.
            ("capabilities", false),
            ("capabilities_read", true),
            ("proc_mounted", true),
            ("tmp_writable", true),
            // A user namespace of its own (without nested ones where bwrap
            // can say so), and the kernel's settings read-only even when
            // lunar runs as root.
            ("own_userns", true),
            ("write_sysctl", false),
        ]),
    );
    assert_no_set_id(&setup, &run);
    let dist = setup.dist();
    assert!(!dist.join("evil.txt").exists());
    assert!(!dist.join("plugins/other").exists());
    assert!(!setup.plugins.join("probe/evil.txt").exists());
    assert!(setup.cache("probe").join("ok.txt").is_file());
}

#[test]
fn a_network_plugin_reaches_the_network_and_nothing_else() {
    if !bwrap_or_skip("a_network_plugin_reaches_the_network_and_nothing_else") {
        return;
    }
    let setup = Setup::new("network");
    let (run, report) = probe(&setup, Some("network"));
    assert_eq!(run["permission"], "network");
    assert_eq!(run["isolation"], "network");
    assert_report(
        &report,
        &with_nesting(&[
            ("connect_local", true),
            ("read_resolv", true),
            ("read_secret", false),
            ("see_secret_dir", false),
            ("see_lunar_home", false),
            ("write_dist", false),
            ("write_run", true),
            ("write_cache", true),
            ("env_home", false),
            ("env_secret", false),
            ("capabilities", false),
            ("capabilities_read", true),
            ("own_userns", true),
            ("write_sysctl", false),
        ]),
    );
    assert_no_set_id(&setup, &run);
    assert!(!setup.dist().join("evil.txt").exists());
}

#[test]
fn a_host_plugin_runs_unisolated() {
    let setup = Setup::new("host");
    let (run, report) = probe(&setup, Some("host"));
    assert_eq!(run["permission"], "host");
    assert_eq!(run["isolation"], "host");
    // Written out as null, not left out.
    assert!(run.as_object().unwrap().contains_key("sandbox_skipped"));
    assert!(run["sandbox_skipped"].is_null(), "{run}");
    assert_report(
        &report,
        &[
            ("read_secret", true),
            ("see_lunar_home", true),
            ("see_project", true),
            ("connect_local", true),
            ("write_dist", true),
            ("write_run", true),
            ("write_cache", true),
            ("env_home", true),
            ("env_secret", true),
        ],
    );
    let output = setup.lunar().args(["plugin", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("host (not isolated)  project"), "{text}");
}

/// The entry program of the fixture plugin copied into `setup`.
fn dir_entry(setup: &Setup) -> PathBuf {
    let dir = setup.plugins.join("fixture");
    let manifest = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    let exec = manifest
        .lines()
        .find(|l| l.starts_with("exec"))
        .and_then(|l| l.split('"').nth(1))
        .unwrap()
        .to_string();
    dir.join(exec)
}

#[test]
fn the_protocol_works_through_the_sandbox() {
    if !bwrap_or_skip("the_protocol_works_through_the_sandbox") {
        return;
    }
    let setup = Setup::new("protocol");
    let dir = setup.plugins.join("fixture");
    copy_dir(&workspace().join("tests/fixtures/plugins/fixture"), &dir);
    let manifest = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        manifest.replace("permission = \"host\"", "permission = \"sandbox\""),
    )
    .unwrap();
    let output = setup.run(&mut setup.lunar(), &["fixture", "b1", "--", "passed", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["result"]["summary"], "fixture passed");
    assert_eq!(document["run"]["isolation"], "sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fixture stderr line"), "{stderr}");
    let dir = run_dir(&setup, "fixture", &document);
    let log = fs::read_to_string(dir.join("run.log")).unwrap();
    assert!(log.contains("fixture stdout line") && log.contains("fixture stderr line"));
    assert_eq!(
        fs::read(dir.join("stdin.json")).unwrap(),
        fs::read(dir.join("context.json")).unwrap()
    );
    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(on_disk, document["run"]);
    // bubblewrap reports an entry killed by a signal as an exit code of
    // 128 + N, which an entry can also exit with: lunar records the code
    // and does not guess a signal.
    let output = setup.run(&mut setup.lunar(), &["fixture", "b1", "--", "signal"]);
    assert_eq!(output.status.code(), Some(1));
    let run = &json(&output)["run"];
    assert_eq!(run["exit_code"], 137);
    assert!(run["signal"].is_null());
    assert_eq!(run["isolation"], "sandbox");
    assert_eq!(run["error"], "the entry exited with code 137");
    // An entry that bubblewrap cannot exec did not run in its sandbox.
    let entry = fs::read_to_string(dir_entry(&setup)).unwrap();
    fs::write(
        dir_entry(&setup),
        entry.replacen("#!", "#!/nonexistent/interpreter\n#", 1),
    )
    .unwrap();
    let output = setup.run(&mut setup.lunar(), &["fixture", "b1", "--", "passed", "b1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let run = &json(&output)["run"];
    assert!(run["isolation"].is_null(), "{run}");
    let error = run["error"].as_str().unwrap();
    assert!(
        error.starts_with(
            "the entry could not be started in the sandbox, so it did not run under sandbox isolation: "
        ),
        "{error}"
    );
    // Nor does --no-sandbox then run it on the host, where its interpreter
    // is (the sandbox has no such path).
    let host_only = fresh("protocol-host-only");
    std::os::unix::fs::symlink("/bin/sh", host_only.join("sh")).unwrap();
    let ran = host_only.join("ran");
    fs::write(
        dir_entry(&setup),
        entry.replacen(
            "#!",
            &format!(
                "#!{}/sh\ntouch '{}'\nexit 1\n#",
                host_only.display(),
                ran.display()
            ),
            1,
        ),
    )
    .unwrap();
    let output = setup.run(
        &mut setup.lunar(),
        &["--no-sandbox", "fixture", "b1", "--", "passed", "b1"],
    );
    assert!(!ran.exists(), "the entry ran on the host");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let run = &json(&output)["run"];
    assert!(run["isolation"].is_null(), "{run}");
    assert!(run["sandbox_skipped"].is_null(), "{run}");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .starts_with("the entry could not be started in the sandbox"),
        "{run}"
    );
    fs::write(dir_entry(&setup), entry).unwrap();
    // A bubblewrap that cannot set up the sandbox (but passes the probe)
    // never starts lunar's helper.
    let fake = fresh("protocol-fake-bwrap");
    executable(
        &fake.join("bwrap"),
        "#!/bin/sh
case \"$*\" in *__sandbox-probe*) exec /usr/bin/bwrap \"$@\" ;; esac\necho 'bwrap: fake setup failure' >&2\nexit 1\n",
    );
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
        &["fixture", "b1", "--", "passed", "b1"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let run = &json(&output)["run"];
    assert!(run["isolation"].is_null(), "{run}");
    assert_eq!(
        run["error"],
        "bubblewrap could not set up the sandbox, so the entry did not run under sandbox isolation: bwrap: fake setup failure"
    );
    // --no-sandbox acts on the probe only: a sandbox that the probe passed
    // and that then fails to start never becomes a host run.
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
        &["--no-sandbox", "fixture", "b1", "--", "passed", "b1"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let run = &json(&output)["run"];
    assert!(run["isolation"].is_null(), "{run}");
    assert!(run.as_object().unwrap().contains_key("sandbox_skipped"));
    assert!(run["sandbox_skipped"].is_null(), "{run}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("note: --no-sandbox changes nothing: bubblewrap works on this host"),
        "{output:?}"
    );
    // An entry that only looks like bubblewrap failing ran in its sandbox.
    setup.plugin(
        "mimic",
        None,
        &format!(
            "#!/bin/bash\ncat > /dev/null\nname=mimic\necho 'bwrap: setting up uid map: Permission denied' >&2\n{PASSED}\nexit 1\n"
        ),
    );
    let output = setup.run(&mut setup.lunar(), &["mimic", "b1"]);
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "sandbox", "{run}");
    assert_eq!(run["result"], "valid", "{run}");
    let output = setup
        .lunar()
        .args(["plugin", "run", "fixture", "b1", "--", "passed", "b1"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("s (sandbox)\n"), "{text}");
}

/// A sandboxed plugin that leaves a link, a FIFO or a link to a device
/// where lunar reads or writes after the run (`$1` says which).
const LEAVER: &str = r#"#!/bin/bash
cat > /dev/null
mode=$1 victim=$2
result() {
  printf '{"schema_version": 1, "plugin": "leaver", "plugin_version": "1", "build_id": "b1", "status": "passed", "summary": "x", "checks": [], "metrics": [], "artifacts": %s, "notes": []}' "$1" > result.json
}
case $mode in
  run-link) ln -s "$victim" run.json; result '[]' ;;
  result-link) ln -s "$victim" result.json ;;
  result-fifo) mkfifo result.json ;;
  result-zero) ln -s /dev/zero result.json ;;
  artifact-link) ln -s "$victim" art; result '["art"]' ;;
  artifact-gone) ln -s "$victim.gone" art; result '["art"]' ;;
  artifact-reserved) mkdir -p run.json/deep; echo x > run.json/deep/a; result '["run.json/deep/a"]' ;;
esac
"#;

#[test]
fn lunar_never_follows_what_a_sandboxed_plugin_leaves_in_its_run_directory() {
    if !bwrap_or_skip("lunar_never_follows_what_a_sandboxed_plugin_leaves_in_its_run_directory") {
        return;
    }
    let setup = Setup::new("leaver");
    setup.plugin("leaver", None, LEAVER);
    // Outside every bind: the plugin can name it, never reach it.
    let victim = setup.root.parent().unwrap().join("victim.json");
    let secret = "{\"schema_version\": \"ghp_FAKE_SECRET\"}";
    let leave = |mode: &str| {
        fs::write(&victim, secret).unwrap();
        // A lunar that blocks on a FIFO or reads /dev/zero would not finish.
        let output = Command::new("timeout")
            .arg("60")
            .arg(env!("CARGO_BIN_EXE_lunar"))
            .args(setup.lunar().get_args())
            .envs(setup.lunar().get_envs().filter_map(|(k, v)| Some((k, v?))))
            .env_remove("LUNAR_HOME")
            .env_remove("CI")
            .env_remove("LUNAR_WARN")
            .env_remove("LUNAR_ALLOW")
            .args(["--json", "plugin", "run", "leaver", "b1", "--", mode])
            .arg(&victim)
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{mode}: lunar hung");
        assert_eq!(fs::read_to_string(&victim).unwrap(), secret, "{mode}");
        let document = json(&output);
        let text = document.to_string();
        assert!(!text.contains("ghp_FAKE_SECRET"), "{mode}: {text}");
        (output.status.code(), document)
    };

    // run.json written through a planted link would overwrite the victim.
    let (code, document) = leave("run-link");
    assert_eq!(code, Some(0), "{document}");
    let run_json = run_dir(&setup, "leaver", &document).join("run.json");
    assert!(fs::symlink_metadata(&run_json).unwrap().is_file());

    for mode in ["result-link", "result-fifo", "result-zero"] {
        let (code, document) = leave(mode);
        assert_eq!(code, Some(1), "{mode}: {document}");
        assert_eq!(document["run"]["result"], "invalid", "{mode}");
        let error = document["run"]["error"].as_str().unwrap();
        assert!(
            error.contains("result.json is not a regular file"),
            "{mode}: {error}"
        );
    }

    // A linked artifact is refused whether its target exists on the host
    // or not: the answer reveals nothing outside the run directory.
    let mut errors = Vec::new();
    for mode in ["artifact-link", "artifact-gone"] {
        let (code, document) = leave(mode);
        assert_eq!(code, Some(1), "{mode}: {document}");
        errors.push(document["run"]["error"].as_str().unwrap().to_string());
    }
    assert!(
        errors[0].contains("artifact \"art\" is not a file or directory"),
        "{errors:?}"
    );
    assert_eq!(errors[0], errors[1]);

    // An artifact below run.json would be gone once lunar writes its record.
    let (code, document) = leave("artifact-reserved");
    assert_eq!(code, Some(1), "{document}");
    assert_eq!(document["run"]["result"], "invalid", "{document}");
    let error = document["run"]["error"].as_str().unwrap();
    assert!(
        error.contains("is at or below run.json, which lunar keeps for itself"),
        "{error}"
    );
}

#[test]
fn a_relative_path_entry_finds_bubblewrap_and_the_entry_from_the_run_directory() {
    if !bwrap_or_skip("a_relative_path_entry_finds_bubblewrap_and_the_entry_from_the_run_directory")
    {
        return;
    }
    let setup = Setup::new("relative-path");
    let base = setup.root.parent().unwrap().to_path_buf();
    // A `bin` entry and bwrap, both found through the relative PATH entry `bin`.
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let bwrap = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("bwrap"))
        .find(|p| p.is_file())
        .unwrap();
    std::os::unix::fs::symlink(&bwrap, bin.join("bwrap")).unwrap();
    executable(
        &bin.join("lunar-plugin-rel"),
        "#!/bin/bash\ncat > /dev/null\nprintf '{\"schema_version\": 1, \"plugin\": \"rel\", \"plugin_version\": \"1\", \"build_id\": \"b1\", \"status\": \"passed\", \"summary\": \"ok\", \"checks\": [], \"metrics\": [], \"artifacts\": [], \"notes\": []}' > result.json\n",
    );
    let dir = setup.plugins.join("rel");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"rel\"\nschema = 1\nversion = \"1\"\n\n[entry]\nbin = \"lunar-plugin-rel\"\n",
    )
    .unwrap();
    for permission in ["sandbox", "network"] {
        let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
        let text = text
            .lines()
            .filter(|l| !l.starts_with("permission"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            dir.join("plugin.toml"),
            format!("permission = \"{permission}\"\n{text}\n"),
        )
        .unwrap();
        let output = setup.run(
            setup
                .lunar()
                .current_dir(&base)
                .env("PATH", "bin:/usr/bin:/bin"),
            &["rel", "b1"],
        );
        assert_eq!(output.status.code(), Some(0), "{permission}: {output:?}");
        let document = json(&output);
        assert_eq!(document["run"]["isolation"], permission);
        assert!(
            document["run"]["argv"][0]
                .as_str()
                .unwrap()
                .starts_with('/'),
            "{document}"
        );
    }
    // A host that refuses a private network namespace still runs a network
    // plugin, which shares the host's: the probe asks only for what it gets.
    let netbin = base.join("netbin");
    fs::create_dir_all(&netbin).unwrap();
    executable(
        &netbin.join("bwrap"),
        &format!(
            "#!/bin/sh\ncase \" $* \" in *\" --share-net \"*) exec {} \"$@\";; esac\necho 'bwrap: creating new namespace failed: Operation not permitted' >&2\nexit 1\n",
            bwrap.display()
        ),
    );
    let path = format!("{}:{}:/usr/bin:/bin", netbin.display(), bin.display());
    let output = setup.run(setup.lunar().env("PATH", &path), &["rel", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        text.replace("permission = \"network\"", "permission = \"sandbox\""),
    )
    .unwrap();
    let output = setup.run(setup.lunar().env("PATH", &path), &["rel", "b1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "plugin.sandbox_unavailable");
}

/// The shell that starts lunar (`$2`...) with descriptors of the directory
/// `$1` and of its file `secret` left open without close-on-exec: 3, 4
/// and, where the limit of open files allows, 1500.
const INHERIT: &str = "exec 3<\"$1\" 4<\"$1/secret\"; ulimit -Sn 2048 2>/dev/null && exec 1500<\"$1/secret\"; shift; exec \"$@\"";

#[test]
fn a_descriptor_that_lunar_inherits_does_not_reach_the_sandbox() {
    if !bwrap_or_skip("a_descriptor_that_lunar_inherits_does_not_reach_the_sandbox") {
        return;
    }
    let setup = Setup::new("inherited-fd");
    setup.plugin(
        "fds",
        None,
        "#!/bin/bash\ncat > /dev/null\nfor f in /proc/$$/fd/*; do echo \"${f##*/} $(readlink \"$f\")\"; done > fds.txt\nprintf '{\"schema_version\": 1, \"plugin\": \"fds\", \"plugin_version\": \"1\", \"build_id\": \"b1\", \"status\": \"passed\", \"summary\": \"ok\", \"checks\": [], \"metrics\": [], \"artifacts\": [\"fds.txt\"], \"notes\": []}' > result.json\n",
    );
    // The caller leaves a directory and a file open without close-on-exec.
    let victim = setup.root.parent().unwrap().join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("secret"), "secret").unwrap();
    let mut lunar = setup.lunar();
    lunar.args(["--json", "plugin", "run", "fds", "b1"]);
    let mut shell = Command::new("bash");
    shell
        .arg("-c")
        .arg(INHERIT)
        .arg("bash")
        .arg(&victim)
        .arg(lunar.get_program())
        .args(lunar.get_args())
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW");
    let output = shell.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    let fds = fs::read_to_string(run_dir(&setup, "fds", &document).join("fds.txt")).unwrap();
    // (The script's own command substitution shows as a pipe.)
    assert!(!fds.contains("victim"), "{fds}");
}

#[test]
fn plugin_text_reaches_the_terminal_escaped_and_in_bounded_lines() {
    let setup = Setup::new("escape");
    // OSC 52 (clipboard), OSC 0 (title), cursor up and erase line, in
    // stderr and in the result; then a long stderr line without a newline.
    setup.plugin(
        "esc",
        Some("host"),
        r#"#!/bin/bash
cat > /dev/null
printf '\033]52;c;Y3VybA==\a\033]0;spoofed\a\033[1A\033[2Kesc 1 on b1: passed\n' >&2
printf 'one\ntwo\n' >&2
head -c 200000 /dev/zero | tr '\0' x >&2
printf '{"schema_version": 1, "plugin": "esc", "plugin_version": "1", "build_id": "b1", "status": "failed", "summary": "\\u001b]0;title\\u0007sum", "checks": [{"name": "c\\u001b[2K", "status": "fail", "expected": "\\u001b[1A", "actual": null, "note": null}], "metrics": [{"name": "m\\u009b", "value": 1, "unit": "u\\u001b", "better": null}], "artifacts": [], "notes": ["n\\u001b]52;c;x\\u0007"]}' > result.json
exit 3
"#,
    );
    // A lunar that loops on a long line would not finish.
    let lunar = setup.lunar();
    let output = Command::new("timeout")
        .arg("60")
        .arg(lunar.get_program())
        .args(lunar.get_args())
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .args(["plugin", "run", "esc", "b1"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        assert!(
            !bytes.contains(&0x1b),
            "{stream} has an escape: {}",
            String::from_utf8_lossy(bytes)
        );
        assert!(!bytes.contains(&0x07), "{stream} has a bell");
        assert!(
            !String::from_utf8_lossy(bytes).contains('\u{9b}'),
            "{stream} has a CSI"
        );
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\\u{1b}]52;c;Y3VybA==\\u{7}"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for shown in [
        "\\u{1b}]0;title\\u{7}sum",
        "c\\u{1b}[2K",
        "m\\u{9b}",
        "n\\u{1b}]52;c;x\\u{7}",
    ] {
        assert!(stdout.contains(shown), "{shown}: {stdout}");
    }
    // The long line arrives in pieces of at most 64 KiB; run.log has it whole.
    let longest = stderr.lines().map(str::len).max().unwrap();
    assert!(longest <= 64 * 1024, "{longest}");
    assert!(stderr.matches('x').count() >= 200_000);
    let runs = setup.dist().join("plugins/esc");
    let run = fs::read_dir(&runs).unwrap().next().unwrap().unwrap().path();
    let log = fs::read(run.join("run.log")).unwrap();
    assert!(
        log.windows(4).any(|w| w == b"\x1b]52"),
        "run.log keeps the raw bytes"
    );
    assert_eq!(
        log.iter().filter(|&&b| b == b'x').count(),
        200_000,
        "each byte once"
    );
    assert_eq!(log.windows(5).filter(|w| w == b"\x1b]52;").count(), 1);
    assert_eq!(log.windows(4).filter(|w| w == b"two\n").count(), 1);
}

/// A result.json that passes, for the plugin `name` on build b1.
const PASSED: &str = r#"printf '{"schema_version": 1, "plugin": "%s", "plugin_version": "1", "build_id": "b1", "status": "passed", "summary": "", "checks": [], "metrics": [], "artifacts": [], "notes": []}' "$name" > result.json"#;

#[test]
fn the_set_id_sweep_reaches_deep_paths_and_never_follows_a_link() {
    if !bwrap_or_skip("the_set_id_sweep_reaches_deep_paths_and_never_follows_a_link") {
        return;
    }
    let setup = Setup::new("sweep");
    let victim = setup.root.parent().unwrap().join("sweep-victim");
    fs::write(&victim, "precious").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o4755)).unwrap();
    setup.plugin(
        "sweep",
        None,
        &format!(
            r#"#!/bin/bash
cat > /dev/null
name=sweep
# Deeper than PATH_MAX below the run directory.
d=.
for i in $(seq 20); do d=$d/$(printf 'd%.0s' $(seq 250)); done
mkdir -p "$d" && cp /usr/bin/id "$d/suid" && chmod 4755 "$d/suid"
mkdir sgid && chmod 2755 sgid
# Links that a sweep by path would follow to the host file.
ln -s "$1" link
ln -s "$1" "$LUNAR_PLUGIN_CACHE/link"
cp /usr/bin/id "$LUNAR_PLUGIN_CACHE/suid" && chmod 6755 "$LUNAR_PLUGIN_CACHE/suid"
{PASSED}
"#
        ),
    );
    let output = setup.run(
        &mut setup.lunar(),
        &["sweep", "b1", "--", victim.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["set_id_cleared"], true, "{document}");
    let dir = run_dir(&setup, "sweep", &document);
    let found = Command::new("find")
        .arg(&dir)
        .arg(setup.cache("sweep"))
        .args(["-perm", "/6000"])
        .output()
        .unwrap();
    assert!(found.stdout.is_empty(), "{found:?}");
    assert!(dir.join("sgid").is_dir());
    let mode = fs::metadata(&victim).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o4755, "a link was followed");
}

#[test]
fn a_sweep_that_cannot_finish_closes_the_run_directory_and_the_cache() {
    if !bwrap_or_skip("a_sweep_that_cannot_finish_closes_the_run_directory_and_the_cache") {
        return;
    }
    let setup = Setup::new("sweep-deep");
    // A sibling at every level keeps one directory open per level, past
    // the open file limit that lunar runs with below. The sweep goes down
    // first into the entry the directory lists last, so the plugin makes
    // that one the next level, whatever order the file system lists in.
    setup.plugin(
        "deep",
        None,
        &format!(
            r#"#!/bin/bash
cat > /dev/null
name=deep
here=$PWD
for i in $(seq 300); do mkdir a b; cd "$(ls -f | grep -x -e a -e b | tail -n 1)"; done
cp /usr/bin/id suid && chmod 4755 suid
cd "$here"
{PASSED}
"#
        ),
    );
    let lunar = setup.lunar();
    let output = Command::new("sh")
        .arg("-c")
        .arg("ulimit -n 128 && exec \"$0\" \"$@\"")
        .arg(lunar.get_program())
        .args(lunar.get_args())
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .args(["--json", "plugin", "run", "deep", "b1"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["set_id_cleared"], false, "{document}");
    let error = document["run"]["error"].as_str().unwrap();
    assert!(
        error.contains("so it made the run directory and the cache 0700: run directory "),
        "{error}"
    );
    assert!(error.contains("Too many open files"), "{error}");
    let dir = run_dir(&setup, "deep", &document);
    for closed in [&dir, &setup.cache("deep")] {
        let mode = fs::metadata(closed).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "{}", closed.display());
    }
}

#[test]
fn runs_of_one_plugin_take_turns_with_its_cache() {
    if !bwrap_or_skip("runs_of_one_plugin_take_turns_with_its_cache") {
        return;
    }
    let setup = Setup::new("turns");
    setup.plugin(
        "turns",
        None,
        &format!(
            r#"#!/bin/bash
cat > /dev/null
name=turns
echo "$1 start" >> "$LUNAR_PLUGIN_CACHE/order"
if [ "$1" = a ]; then
  # Wait (at most 60 s) until the test lets the first run go.
  for i in $(seq 600); do [ -e "$LUNAR_PLUGIN_CACHE/release" ] && break; sleep 0.1; done
fi
echo "$1 end" >> "$LUNAR_PLUGIN_CACHE/order"
{PASSED}
"#
        ),
    );
    let spawn = |which: &str| {
        let mut command = setup.lunar();
        command
            .args(["plugin", "run", "turns", "b1", "--", which])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        command.spawn().unwrap()
    };
    let mut first = spawn("a");
    let order = |setup: &Setup| {
        if !setup.home.join("plugin-cache/project").is_dir() {
            return String::new();
        }
        fs::read_to_string(setup.cache("turns").join("order")).unwrap_or_default()
    };
    let started = Instant::now();
    while !order(&setup).contains("a start") {
        assert!(
            started.elapsed().as_secs() < 60,
            "the first run did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut second = spawn("b");
    // The second run says it waits, and does not start its entry.
    let mut stderr = BufReader::new(second.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "the second run ended without waiting"
        );
        if line.contains("plugin turns cache") && line.contains("waiting for another run") {
            break;
        }
    }
    assert_eq!(order(&setup), "a start\n");
    fs::write(setup.cache("turns").join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert!(second.wait().unwrap().success(), "{rest}");
    assert_eq!(order(&setup), "a start\na end\nb start\nb end\n");
}

#[test]
fn without_a_working_bubblewrap_a_sandboxed_plugin_does_not_run() {
    let setup = Setup::new("no-bwrap");
    for permission in [None, Some("network")] {
        setup.plugin("probe", permission, PROBE);
        // No bwrap in PATH.
        let empty = fresh("no-bwrap-path");
        let output = setup.run(setup.lunar().env("PATH", &empty), &["probe", "b1"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = &json(&output)["error"];
        assert_eq!(error["code"], "plugin.sandbox_unavailable");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("bwrap (bubblewrap) is not in PATH"),
            "{message}"
        );
        assert!(message.contains("does not run it unisolated"), "{message}");
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("apparmor"), "{hint}");
        assert!(
            hint.contains("`lunar plugin run --no-sandbox probe <BUILD>`"),
            "{hint}"
        );
        // A bwrap that cannot create the namespaces.
        let fake = fresh("no-bwrap-fake");
        executable(
            &fake.join("bwrap"),
            "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
        );
        let output = setup.run(setup.lunar().env("PATH", &fake), &["probe", "b1"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = &json(&output)["error"];
        assert_eq!(error["code"], "plugin.sandbox_unavailable");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("setting up uid map: Permission denied"),
            "{message}"
        );
        // A bwrap that runs the command without a user namespace (one
        // that treats it as optional, say) is no sandbox either.
        executable(
            &fake.join("bwrap"),
            "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
        );
        let output = setup.run(
            setup
                .lunar()
                .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
            &["probe", "b1"],
        );
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = &json(&output)["error"];
        assert_eq!(error["code"], "plugin.sandbox_unavailable");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("without a user namespace of its own"),
            "{message}"
        );
        // The entry never ran: no run directory.
        assert!(!setup.dist().join("plugins/probe").exists());
    }
}

/// A `sandbox` plugin that needs nothing but the shell's builtins (so it
/// runs with a PATH that has no bwrap and nothing else): it writes what it
/// sees of its environment to report.txt.
const BARE: &str = "#!/bin/sh\nwhile IFS= read -r line; do :; done\necho \"secret=${LUNAR_TEST_SECRET:-unset} home=${HOME:-unset} out=${LUNAR_PLUGIN_OUT:+set}\" > report.txt\nprintf '%s\\n' '{\"schema_version\": 1, \"plugin\": \"bare\", \"plugin_version\": \"1\", \"build_id\": \"b1\", \"status\": \"passed\", \"summary\": \"bare\", \"checks\": [], \"metrics\": [], \"artifacts\": [\"report.txt\"], \"notes\": []}' > result.json\n";

/// A bwrap that cannot create the namespaces, first in PATH.
fn failing_bwrap(name: &str) -> String {
    let fake = fresh(name);
    executable(
        &fake.join("bwrap"),
        "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
    );
    format!("{}:/usr/bin:/bin", fake.display())
}

#[test]
fn no_sandbox_runs_a_plugin_on_the_host_only_where_bubblewrap_does_not_work() {
    let setup = Setup::new("no-sandbox");
    setup.plugin("bare", None, BARE);
    let empty = fresh("no-sandbox-path");
    // No bwrap in PATH: refused without the switch, on the host with it.
    let output = setup.run(setup.lunar().env("PATH", &empty), &["bare", "b1"]);
    error(&output, "plugin.sandbox_unavailable", 1);
    assert_eq!(runs(&setup, "bare"), 0);
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", &empty)
            .env("LUNAR_TEST_SECRET", "do not pass"),
        &["--no-sandbox", "bare", "b1"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "warning: plugin bare is not isolated (--no-sandbox): bwrap (bubblewrap) is not in PATH"
        ),
        "{stderr}"
    );
    let document = json(&output);
    let run = &document["run"];
    assert_eq!(run["permission"], "sandbox");
    assert_eq!(run["isolation"], "host");
    assert_eq!(
        run["sandbox_skipped"],
        serde_json::json!({"requested": "sandbox", "reason": "bwrap (bubblewrap) is not in PATH"})
    );
    assert!(run.as_object().unwrap().contains_key("set_id_cleared"));
    assert!(run["set_id_cleared"].is_null());
    let dir = run_dir(&setup, "bare", &document);
    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(on_disk["sandbox_skipped"], run["sandbox_skipped"]);
    // The entry gets the sandbox's environment, not lunar's.
    assert_eq!(
        fs::read_to_string(dir.join("report.txt")).unwrap(),
        "secret=unset home=unset out=set\n"
    );
    // The text form says so on every run, after the switch as well.
    let output = setup
        .lunar()
        .env("PATH", &empty)
        .args(["plugin", "run", "bare", "b1", "--no-sandbox"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("(host (not isolated: --no-sandbox))"),
        "{stdout}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("warning: plugin bare is not isolated"),
        "{output:?}"
    );
    // After `--` the switch is the plugin's argument, not lunar's.
    let output = setup.run(
        setup.lunar().env("PATH", &empty),
        &["bare", "b1", "--", "--no-sandbox"],
    );
    error(&output, "plugin.sandbox_unavailable", 1);

    // A bwrap that cannot create the namespaces: a network plugin runs on
    // the host with the sandbox's environment, but sees and reaches what
    // lunar's user does.
    let path = failing_bwrap("no-sandbox-fake");
    setup.plugin("probe", Some("network"), PROBE);
    let fake_home = setup.root.parent().unwrap().join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    let secret = fake_home.join("secret");
    fs::write(&secret, "secret").unwrap();
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", &path)
            .env("HOME", &fake_home)
            .env("SSH_AUTH_SOCK", fake_home.join("agent.sock"))
            .env("LUNAR_TEST_SECRET", "do not pass")
            .env("LUNAR_PLUGIN_EXTRA", "passed")
            .env("LANG", "C.UTF-8"),
        &[
            "--no-sandbox",
            "probe",
            "b1",
            "--",
            secret.to_str().unwrap(),
            "9",
            setup.home.to_str().unwrap(),
            setup.root.to_str().unwrap(),
            "/nonexistent",
            "on-host",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    let run = &document["run"];
    assert_eq!(run["isolation"], "host");
    assert_eq!(run["sandbox_skipped"]["requested"], "network");
    let reason = run["sandbox_skipped"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("setting up uid map: Permission denied"),
        "{reason}"
    );
    let report =
        fs::read_to_string(run_dir(&setup, "probe", &document).join("report.txt")).unwrap();
    let report: Vec<String> = report.lines().map(str::to_string).collect();
    assert_report(
        &report,
        &[
            ("read_secret", true),
            ("see_project", true),
            ("write_dist", true),
            ("env_home", false),
            ("env_secret", false),
            ("env_ssh", false),
            ("env_extra", true),
            ("env_lang", true),
        ],
    );

    // No descriptor that lunar inherited reaches it either.
    setup.plugin(
        "fds",
        None,
        "#!/bin/bash\ncat > /dev/null\nfor f in /proc/$$/fd/*; do echo \"${f##*/} $(readlink \"$f\")\"; done > fds.txt\nprintf '{\"schema_version\": 1, \"plugin\": \"fds\", \"plugin_version\": \"1\", \"build_id\": \"b1\", \"status\": \"passed\", \"summary\": \"ok\", \"checks\": [], \"metrics\": [], \"artifacts\": [\"fds.txt\"], \"notes\": []}' > result.json\n",
    );
    let victim = setup.root.parent().unwrap().join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("secret"), "secret").unwrap();
    let mut lunar = setup.lunar();
    lunar
        .env("PATH", &path)
        .args(["--json", "plugin", "run", "--no-sandbox", "fds", "b1"]);
    let output = Command::new("bash")
        .arg("-c")
        .arg(INHERIT)
        .arg("bash")
        .arg(&victim)
        .arg(lunar.get_program())
        .args(lunar.get_args())
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["isolation"], "host");
    let fds = fs::read_to_string(run_dir(&setup, "fds", &document).join("fds.txt")).unwrap();
    assert!(!fds.contains("victim"), "{fds}");
}

#[test]
fn no_sandbox_never_acts_on_a_probe_failure_that_may_pass() {
    let setup = Setup::new("no-sandbox-passing");
    setup.plugin("bare", None, BARE);
    let fake = fresh("no-sandbox-passing-bwrap");
    for (script, passes) in [
        // Out of processes or memory: may pass.
        (
            "echo 'bwrap: Creating new namespace failed: Resource temporarily unavailable' >&2\nexit 1",
            true,
        ),
        (
            "echo 'bwrap: Creating new namespace failed: Cannot allocate memory' >&2\nexit 1",
            true,
        ),
        // Out of user namespaces (the per-user quota, which is not 0 here).
        (
            "echo 'bwrap: Creating new namespace failed: No space left on device' >&2\nexit 1",
            true,
        ),
        // Killed (the OOM killer, say): may pass too.
        ("kill -KILL $$", true),
        // The sandbox was set up, and lunar died in it of signal 9, which
        // bwrap reports as 137, or could not be started in it.
        ("exit 137", true),
        (
            "echo 'bwrap: execvp /gone/lunar: No such file or directory' >&2\nexit 1",
            true,
        ),
        // No word from bwrap: lunar's probe command failed in the sandbox,
        // or reported no namespace.
        (
            "echo 'lunar: the probe cannot read /proc/self/ns/user' >&2\nexit 1",
            true,
        ),
        ("exit 1", true),
        ("exit 0", true),
        // Killed by seccomp, which refuses the namespaces every time.
        ("kill -SYS $$", false),
        // A plain refusal.
        (
            "echo 'bwrap: Creating new namespace failed: Operation not permitted' >&2\nexit 1",
            false,
        ),
    ] {
        executable(&fake.join("bwrap"), &format!("#!/bin/sh\n{script}\n"));
        let output = setup.run(
            setup.lunar().env("PATH", &fake),
            &["--no-sandbox", "bare", "b1"],
        );
        if passes {
            let err = error(&output, "plugin.sandbox_unavailable", 1);
            let message = err["message"].as_str().unwrap();
            assert!(
                message.contains("--no-sandbox acts only when this host cannot sandbox at all, which this failure does not show"),
                "{script}: {message}"
            );
            assert_eq!(runs(&setup, "bare"), 0, "{script}");
        } else {
            assert_eq!(output.status.code(), Some(0), "{script}: {output:?}");
            let run = &json(&output)["run"];
            assert_eq!(run["isolation"], "host", "{script}");
            assert_eq!(run["sandbox_skipped"]["requested"], "sandbox", "{script}");
        }
    }
}

#[test]
fn a_bwrap_that_cannot_be_started_passes_to_the_next_of_path() {
    let setup = Setup::new("no-sandbox-unstartable");
    setup.plugin("bare", None, BARE);
    let first = fresh("no-sandbox-unstartable-first");
    executable(&first.join("bwrap"), "#!/nonexistent/interpreter\nexit 0\n");
    // Alone in PATH, it is no bubblewrap at all.
    let output = setup.run(
        setup.lunar().env("PATH", &first),
        &["--no-sandbox", "bare", "b1"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "host", "{run}");
    let reason = run["sandbox_skipped"]["reason"].as_str().unwrap();
    assert!(reason.contains("cannot run"), "{reason}");
    // Before another one, the probe goes on to that one.
    let second = failing_bwrap("no-sandbox-unstartable-second");
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:{second}", first.display())),
        &["--no-sandbox", "bare", "b1"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let reason = json(&output)["run"]["sandbox_skipped"]["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reason.contains("setting up uid map"), "{reason}");
    // A wrapper (or the dynamic loader) that cannot start the real one
    // exits 127: alone, that shows nothing about the host.
    let wrapper = fresh("no-sandbox-unstartable-wrapper");
    executable(
        &wrapper.join("bwrap"),
        "#!/bin/sh\nexec /nonexistent/bwrap \"$@\"\n",
    );
    let alone = setup.run(
        setup.lunar().env("PATH", &wrapper),
        &["--no-sandbox", "bare", "b1"],
    );
    let err = error(&alone, "plugin.sandbox_unavailable", 1);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("which this failure does not show"),
        "{err}"
    );
    // Nor does one that can never start, after it or before it, show it,
    // nor one after it that the host refuses.
    for path in [
        format!("{}:{}", wrapper.display(), first.display()),
        format!("{}:{}", first.display(), wrapper.display()),
        format!("{}:{second}", wrapper.display()),
    ] {
        let output = setup.run(
            setup.lunar().env("PATH", &path),
            &["--no-sandbox", "bare", "b1"],
        );
        let err = error(&output, "plugin.sandbox_unavailable", 1);
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("/nonexistent/bwrap"),
            "{path}: {err}"
        );
    }
    // A wrapper whose target cannot be executed exits 126, and one that
    // is a link to itself cannot be looked up (ELOOP): alone, neither
    // shows anything about the host either.
    let denied = fresh("no-sandbox-unstartable-denied");
    fs::write(denied.join("real"), "#!/bin/sh\n").unwrap();
    executable(
        &denied.join("bwrap"),
        &format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            denied.join("real").display()
        ),
    );
    let looped = fresh("no-sandbox-unstartable-loop");
    std::os::unix::fs::symlink("bwrap", looped.join("bwrap")).unwrap();
    let before = runs(&setup, "bare");
    for dir in [&denied, &looped] {
        let output = setup.run(
            setup.lunar().env("PATH", dir),
            &["--no-sandbox", "bare", "b1"],
        );
        error(&output, "plugin.sandbox_unavailable", 1);
        assert_eq!(runs(&setup, "bare"), before, "{}", dir.display());
    }
    // And where a later one works, the plugin runs in its sandbox.
    if !bwrap_or_skip("a_bwrap_that_cannot_be_started_passes_to_the_next_of_path") {
        return;
    }
    for broken in [&first, &wrapper, &denied] {
        let output = setup.run(
            setup
                .lunar()
                .env("PATH", format!("{}:/usr/bin:/bin", broken.display())),
            &["--no-sandbox", "bare", "b1"],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let run = &json(&output)["run"];
        assert_eq!(run["isolation"], "sandbox", "{}: {run}", broken.display());
        assert!(run["sandbox_skipped"].is_null(), "{run}");
    }
}

#[test]
fn a_refusal_counts_only_when_a_second_probe_gives_it_too() {
    if !bwrap_or_skip("a_refusal_counts_only_when_a_second_probe_gives_it_too") {
        return;
    }
    // A bwrap that refuses once (a race with the host, say), then works.
    let setup = Setup::new("no-sandbox-twice");
    setup.plugin("bare", None, BARE);
    let fake = fresh("no-sandbox-twice-bwrap");
    let once = fake.join("once");
    executable(
        &fake.join("bwrap"),
        &format!(
            "#!/bin/sh\nif [ ! -e '{once}' ]; then : > '{once}'; echo 'bwrap: setting up uid map: Permission denied' >&2; exit 1; fi\nexec /usr/bin/bwrap \"$@\"\n",
            once = once.display()
        ),
    );
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
        &["--no-sandbox", "bare", "b1"],
    );
    assert!(once.exists());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "sandbox", "{run}");
    assert!(run["sandbox_skipped"].is_null(), "{run}");
    // The same for a probe run once in lunar's own user namespace, and for
    // a bwrap too old for --disable-userns, which is probed again without.
    for first_try in [
        "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"",
        "echo 'bwrap: setting up uid map: Permission denied' >&2; exit 1",
    ] {
        fs::remove_file(&once).unwrap();
        executable(
            &fake.join("bwrap"),
            &format!(
                "#!/bin/sh\ncase \" $* \" in *' --disable-userns '*) echo 'bwrap: Unknown option --disable-userns' >&2; exit 1 ;; esac\nif [ ! -e '{once}' ]; then : > '{once}'; {first_try}; fi\nexec /usr/bin/bwrap \"$@\"\n",
                once = once.display()
            ),
        );
        let output = setup.run(
            setup
                .lunar()
                .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
            &["--no-sandbox", "bare", "b1"],
        );
        assert!(once.exists(), "{first_try}");
        assert_eq!(output.status.code(), Some(0), "{first_try}: {output:?}");
        let run = &json(&output)["run"];
        assert_eq!(run["isolation"], "sandbox", "{first_try}: {run}");
    }
    // A refusal followed by a failure that may pass is no refusal.
    fs::remove_file(&once).unwrap();
    executable(
        &fake.join("bwrap"),
        &format!(
            "#!/bin/sh\nif [ ! -e '{once}' ]; then : > '{once}'; echo 'bwrap: setting up uid map: Permission denied' >&2; exit 1; fi\necho 'bwrap: Creating new namespace failed: Resource temporarily unavailable' >&2\nexit 1\n",
            once = once.display()
        ),
    );
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display())),
        &["--no-sandbox", "bare", "b1"],
    );
    let err = error(&output, "plugin.sandbox_unavailable", 1);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("Resource temporarily unavailable"),
        "{err}"
    );
}

#[test]
fn the_probe_needs_no_program_of_path_but_bubblewrap() {
    if !bwrap_or_skip("the_probe_needs_no_program_of_path_but_bubblewrap") {
        return;
    }
    // A PATH with a working bwrap and nothing else: the probe still finds
    // the sandbox, so --no-sandbox changes nothing.
    let setup = Setup::new("probe-path");
    setup.plugin("bare", None, BARE);
    let bin = fresh("probe-path-bin");
    let bwrap = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("bwrap"))
        .find(|path| path.is_file())
        .unwrap();
    std::os::unix::fs::symlink(&bwrap, bin.join("bwrap")).unwrap();
    let output = setup.run(
        setup.lunar().env("PATH", &bin),
        &["--no-sandbox", "bare", "b1"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "sandbox", "{run}");
    assert!(run["sandbox_skipped"].is_null(), "{run}");
}

#[test]
fn no_sandbox_changes_nothing_where_bubblewrap_works() {
    if !bwrap_or_skip("no_sandbox_changes_nothing_where_bubblewrap_works") {
        return;
    }
    let setup = Setup::new("no-sandbox-works");
    setup.plugin("bare", None, BARE);
    let output = setup.run(&mut setup.lunar(), &["--no-sandbox", "bare", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "note: --no-sandbox changes nothing: bubblewrap works on this host, so plugin bare runs sandboxed (sandbox)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("warning:"), "{stderr}");
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "sandbox");
    assert!(run.as_object().unwrap().contains_key("sandbox_skipped"));
    assert!(run["sandbox_skipped"].is_null(), "{run}");
    assert_eq!(run["set_id_cleared"], true);
    // A host plugin runs on the host anyway.
    setup.plugin(
        "hosted",
        Some("host"),
        &BARE.replace("\"bare\"", "\"hosted\""),
    );
    let output = setup.run(&mut setup.lunar(), &["--no-sandbox", "hosted", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("note: --no-sandbox changes nothing: plugin hosted has permission host"),
        "{output:?}"
    );
    let run = &json(&output)["run"];
    assert_eq!(run["isolation"], "host");
    assert!(run["sandbox_skipped"].is_null(), "{run}");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

const VENDOR_URL: &str = "github.com/Lunation-Studio/lunarkernel_vendor_oss";

/// A vendor repository next to the project of `setup` whose vendor.toml
/// declares `plugins` (`(path, permission)`; each entry is the probe
/// plugin), with `extra` lines in vendor.toml; the project's vendor is it.
/// Returns the repository and its commit.
fn vendor_repo(setup: &Setup, plugins: &[(&str, Option<&str>)], extra: &str) -> (PathBuf, String) {
    let repo = setup.root.parent().unwrap().join("vendor");
    if !repo.join(".git").exists() {
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
        fs::write(
            setup.root.join("lunar.toml"),
            lunar_vendor_only(&lunar_toml)
                .replace("../../../../lunarkernel_vendor_oss", "../vendor"),
        )
        .unwrap();
    }
    let list: Vec<String> = plugins.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    fs::write(
        repo.join("vendor.toml"),
        format!(
            "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [{}]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n",
            list.join(", ")
        ),
    )
    .unwrap();
    for (path, permission) in plugins {
        let dir = repo.join(path);
        let name = path.rsplit('/').next().unwrap();
        fs::create_dir_all(&dir).unwrap();
        let permission = permission.map_or(String::new(), |p| format!("permission = \"{p}\"\n"));
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\n{permission}schema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n"
            ),
        )
        .unwrap();
        executable(&dir.join("run.sh"), PROBE);
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "vendor"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    (repo, commit)
}

fn lunar_json(setup: &Setup, args: &[&str]) -> Output {
    setup.lunar().arg("--json").args(args).output().unwrap()
}

fn error(output: &Output, code: &str, exit: i32) -> serde_json::Value {
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    let error = json(output)["error"].clone();
    assert_eq!(error["code"], code, "{error}");
    error
}

fn write_command(repo: &Path, path: &str, reads: &str, script: &str) {
    let dir = repo.join(path);
    let manifest = dir.join("plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        text.replace(
            "[entry]",
            &format!("commands = [\"publish\"]\nreads = {reads}\n\n[entry]"),
        ),
    )
    .unwrap();
    executable(&dir.join("run.sh"), script);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "declare a command"]);
}

fn lock_command_vendor(setup: &Setup) {
    for args in [
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"][..],
        &["vendor", "lock"],
    ] {
        let output = lunar_json(setup, args);
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn locked_writes_no_lock_and_passes_when_nothing_changes() {
    let setup = Setup::new("locked");
    vendor_repo(&setup, &[("tools/exporter", None)], "");
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert!(output.status.success(), "{output:?}");
    let lock = setup.root.join("lunar.lock");
    assert!(!lock.exists());
    let output = lunar_json(&setup, &["--locked", "vendor", "lock"]);
    let refused = error(&output, "lock.locked", 4);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .ends_with("would be created, and --locked forbids writing it"),
        "{refused}"
    );
    assert!(!lock.exists());
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let written = fs::read(&lock).unwrap();
    // Nothing to write: --locked passes.
    let output = lunar_json(&setup, &["--locked", "vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    // A change: refused, and the lock stays as it was.
    let (repo, _) = vendor_repo(
        &setup,
        &[("tools/exporter", None), ("tools/probe", None)],
        "",
    );
    assert!(repo.join("tools/probe").is_dir());
    let output = lunar_json(&setup, &["--locked", "vendor", "lock"]);
    let refused = error(&output, "lock.locked", 4);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .ends_with("would change, and --locked forbids writing it"),
        "{refused}"
    );
    assert_eq!(fs::read(&lock).unwrap(), written);
}

#[test]
fn command_arguments_and_builtin_typos_fail_before_project_load() {
    use std::os::unix::ffi::OsStringExt as _;
    let setup = Setup::new("command-arguments");
    fs::remove_file(setup.root.join("lunar.toml")).unwrap();
    let output = setup.lunar().args(["bulid", "--json"]).output().unwrap();
    let typo = error(&output, "cli.usage", 4);
    assert!(
        typo["message"].as_str().unwrap().contains("'build'"),
        "{typo}"
    );
    for args in [
        &["publish", "--out", "--json"][..],
        &["publish", "--out=one", "--out", "two", "--json"],
        &["publish", "--json", "--json"],
        &["publish", "--input=[1]", "--json"],
        &["publish", "--input={}", "--input", "{}", "--json"],
    ] {
        let output = setup.lunar().args(args).output().unwrap();
        error(&output, "cli.argument_invalid", 4);
    }
    let non_utf8 = std::ffi::OsString::from_vec(vec![0xff]);
    let output = setup
        .lunar()
        .args(["publish", "--json", "--"])
        .arg(&non_utf8)
        .output()
        .unwrap();
    error(&output, "cli.argument_invalid", 4);
    let output = setup.lunar().arg(&non_utf8).arg("--json").output().unwrap();
    error(&output, "cli.argument_invalid", 4);
    let output = setup
        .lunar()
        .args(["--json", "build"])
        .arg(&non_utf8)
        .output()
        .unwrap();
    error(&output, "cli.usage", 4);
    let output = setup
        .lunar()
        .args(["--json", "--warn"])
        .arg(&non_utf8)
        .arg("publish")
        .output()
        .unwrap();
    error(&output, "cli.usage", 4);
    let output = setup.lunar().args(["publish", "--json"]).output().unwrap();
    error(&output, "project.not_found", 4);
}

#[test]
fn command_lookup_respects_the_lock_and_project_overrides() {
    let setup = Setup::new("command-providers");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    let output = setup.lunar().args(["publish", "--json"]).output().unwrap();
    error(&output, "cli.command_unknown", 4);
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nexit 1\n",
    );
    lock_command_vendor(&setup);

    let output = lunar_json(&setup, &["plugin", "list"]);
    let list = json(&output);
    assert_eq!(
        listed(&list, "exporter")["commands"],
        serde_json::json!(["publish"])
    );
    assert_eq!(
        listed(&list, "exporter")["reads"],
        serde_json::json!(["vendor"])
    );
    let output = lunar_json(&setup, &["plugin", "show", "exporter"]);
    assert_eq!(
        json(&output)["manifest"]["commands"],
        serde_json::json!(["publish"])
    );
    let output = lunar_json(&setup, &["help", "publish"]);
    let help = error(&output, "cli.argument_invalid", 4);
    assert!(
        help["hint"]
            .as_str()
            .unwrap()
            .contains("lunar publish --help")
    );
    let output = lunar_json(&setup, &["publish", "--lunar-dir=."]);
    error(&output, "cli.argument_invalid", 4);
    let output = lunar_json(&setup, &["publish", "--vendor-dir=bogus=."]);
    error(&output, "vendor.unknown", 4);
    let output = lunar_json(&setup, &["publish", "--out", setup.root.to_str().unwrap()]);
    error(&output, "command.out_invalid", 4);

    setup.plugin("exporter", None, PROBE);
    let output = lunar_json(&setup, &["publish"]);
    error(&output, "cli.command_unknown", 4);
    let manifest = setup.plugins.join("exporter/plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, format!("commands = [\"publish\"]\n{text}")).unwrap();
    let output = lunar_json(&setup, &["publish"]);
    error(&output, "config.invalid", 4);
}

#[test]
fn command_plugin_tools_are_listed_with_their_input_schemas() {
    let setup = Setup::new("command-tools");
    let (repo, _) = vendor_repo(
        &setup,
        &[("tools/exporter", None), ("tools/probe", None)],
        "",
    );
    let dir = repo.join("tools/exporter");
    let manifest = dir.join("plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap().replace(
        "[entry]",
        "commands = [\"publish\", \"report\", \"broken\"]\n\n[entry]",
    );
    fs::write(
        &manifest,
        format!(
            "{text}\n[mcp.report]\ndescription = \"Reports\\u001b.\"\ninput = \"schemas/report.json\"\n\n[mcp.broken]\ndescription = \"Broken.\"\ninput = \"schemas/list.json\"\n\n[mcp.publish]\ndescription = \"Publishes.\"\n"
        ),
    )
    .unwrap();
    let schema = serde_json::json!({"type": "object", "properties": {"id": {"type": "string"}}});
    fs::create_dir(dir.join("schemas")).unwrap();
    fs::write(dir.join("schemas/report.json"), schema.to_string()).unwrap();
    fs::write(dir.join("schemas/list.json"), "[]").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "offer tools"]);
    lock_command_vendor(&setup);

    let tools = serde_json::json!([
        {
            "command": "broken",
            "description": "Broken.",
            "input_schema": null,
            "problem": "input schemas/list.json: not a JSON object",
        },
        {
            "command": "publish",
            "description": "Publishes.",
            "input_schema": {"type": "object", "properties": {}, "additionalProperties": false},
            "problem": null,
        },
        {
            "command": "report",
            "description": "Reports\u{1b}.",
            "input_schema": schema,
            "problem": null,
        },
    ]);
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert!(output.status.success(), "{output:?}");
    let list = json(&output);
    assert_eq!(listed(&list, "exporter")["mcp"], tools);
    assert_eq!(listed(&list, "probe")["mcp"], serde_json::json!([]));

    let output = lunar_json(&setup, &["plugin", "show", "exporter"]);
    assert!(output.status.success(), "{output:?}");
    let show = json(&output);
    assert_eq!(show["mcp"], tools);
    assert_eq!(
        show["manifest"]["mcp"]["report"],
        serde_json::json!({"description": "Reports\u{1b}.", "input": "schemas/report.json"})
    );
    let output = lunar_json(&setup, &["plugin", "show", "probe"]);
    assert_eq!(json(&output)["mcp"], serde_json::json!([]));
    assert!(json(&output)["manifest"].get("mcp").is_none());

    let output = setup
        .lunar()
        .args(["plugin", "show", "exporter"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(
            "mcp: broken - Broken.\n  input not usable: input schemas/list.json: not a JSON object\nmcp: publish - Publishes.\nmcp: report - Reports\\u{1b}.\n"
        ),
        "{text}"
    );
}

/// The responses of `lunar mcp` to `requests` (method, params), one at a
/// time, after the handshake.
#[cfg(feature = "mcp")]
fn mcp_exchange(setup: &Setup, requests: &[(&str, serde_json::Value)]) -> Vec<serde_json::Value> {
    use std::io::Write as _;
    let mut child = setup
        .lunar()
        .arg("mcp")
        .current_dir(&setup.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let initialize = (
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        }),
    );
    let mut responses = Vec::new();
    for (id, (method, params)) in std::iter::once(&initialize).chain(requests).enumerate() {
        let request =
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{request}").unwrap();
        if id == 0 {
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
            )
            .unwrap();
        }
        stdin.flush().unwrap();
        let response = loop {
            let mut line = String::new();
            assert!(
                stdout.read_line(&mut line).unwrap() > 0,
                "the server closed stdout"
            );
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                break message;
            }
        };
        if id > 0 {
            responses.push(response);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    responses
}

#[cfg(feature = "mcp")]
#[test]
fn the_mcp_server_offers_and_runs_the_tools_of_a_locked_command_plugin() {
    if !bwrap_or_skip("the_mcp_server_offers_and_runs_the_tools_of_a_locked_command_plugin") {
        return;
    }
    let setup = Setup::new("command-mcp");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    let dir = repo.join("tools/exporter");
    let manifest = dir.join("plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap().replace(
        "[entry]",
        "commands = [\"report\", \"broken\", \"publish\"]\n\n[entry]",
    );
    fs::write(
        &manifest,
        format!(
            "{text}\n[mcp.report]\ndescription = \"Reports.\"\ninput = \"report.json\"\n\n[mcp.broken]\ndescription = \"Broken.\"\ninput = \"list.json\"\n"
        ),
    )
    .unwrap();
    let schema = serde_json::json!({"type": "object", "properties": {"id": {"type": "string"}}});
    fs::write(dir.join("report.json"), schema.to_string()).unwrap();
    fs::write(dir.join("list.json"), "[]").unwrap();
    // The document is the context the plugin got.
    executable(
        &dir.join("run.sh"),
        "#!/bin/sh\nset -eu\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":%s,\"text\":\"\"}' \"$(cat context.json)\" >result.json\n",
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "offer tools"]);
    lock_command_vendor(&setup);

    let responses = mcp_exchange(
        &setup,
        &[
            ("tools/list", serde_json::json!({})),
            (
                "tools/call",
                serde_json::json!({ "name": "plugin_report", "arguments": { "id": "a" } }),
            ),
            (
                "tools/call",
                serde_json::json!({ "name": "plugin_publish", "arguments": {} }),
            ),
            (
                "tools/call",
                serde_json::json!({ "name": "plugin_broken", "arguments": {} }),
            ),
        ],
    );
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    let offered: Vec<_> = tools
        .iter()
        .filter(|tool| tool["name"].as_str().unwrap().starts_with("plugin_"))
        .collect();
    // Only the commands marked for MCP whose input schema is usable.
    assert_eq!(offered.len(), 1, "{offered:?}");
    let tool = offered[0];
    assert_eq!(tool["name"], "plugin_report");
    assert_eq!(tool["inputSchema"], schema);
    assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
    assert_eq!(tool["annotations"]["openWorldHint"], false, "{tool}");
    let description = tool["description"].as_str().unwrap();
    assert!(
        description.contains("exporter") && description.ends_with("Reports."),
        "{description}"
    );

    let result = &responses[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    let context = &result["structuredContent"];
    assert_eq!(context["stage"], "command", "{context}");
    assert_eq!(context["command"]["name"], "report", "{context}");
    assert_eq!(
        context["command"]["input"],
        serde_json::json!({ "id": "a" }),
        "{context}"
    );
    assert_eq!(
        context["command"]["args"],
        serde_json::json!([]),
        "{context}"
    );
    for refused in &responses[2..] {
        assert!(
            refused["error"].is_object() || refused["result"]["isError"] == true,
            "{refused}"
        );
    }
    // lunar itself refuses input for a command that is not offered, or
    // whose schema is not usable.
    for (command, why) in [
        (
            "publish",
            "plugin exporter has no [mcp.publish] in its plugin.toml",
        ),
        ("broken", "input list.json: not a JSON object"),
    ] {
        let output = lunar_json(&setup, &[command, "--input={}"]);
        let refused = error(&output, "cli.argument_invalid", 4);
        assert_eq!(
            refused["message"],
            format!("--input: {command} takes no input: {why}"),
            "{refused}"
        );
    }
}

#[test]
fn command_lookup_requires_each_locked_plugin_to_be_extracted() {
    let setup = Setup::new("command-omitted-manifest");
    let (repo, _) = vendor_repo(
        &setup,
        &[("tools/exporter", None), ("tools/unused", None)],
        "",
    );
    write_command(&repo, "tools/exporter", "[]", "#!/bin/sh\nexit 1\n");
    fs::write(
        repo.join(".gitattributes"),
        "tools/unused/plugin.toml export-ignore\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["commit", "-q", "-m", "omit a manifest from archives"],
    );
    lock_command_vendor(&setup);
    let output = lunar_json(&setup, &["publish"]);
    let failed_lookup = error(&output, "plugin.not_extracted", 4);
    assert!(
        failed_lookup["message"]
            .as_str()
            .unwrap()
            .contains("plugin unused")
    );
}

#[test]
fn command_exec_receives_context_and_installs_only_a_pass() {
    if !bwrap_or_skip("command_exec_receives_context_and_installs_only_a_pass") {
        return;
    }
    let setup = Setup::new("command-exec");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor", "lunar", "plugins"]"#,
        r#"#!/bin/sh
set -eu
cat > input.json
cmp context.json input.json
test -f /lunar/src/vendor/vendor.toml
test -f /lunar/src/lunar/one
test ! -d /lunar/plugin/target
if (printf nope > /lunar/src/lunar/one) 2>/dev/null; then exit 1; fi
test -z "${HOME:-}"
echo ignored
echo ignored >&2
if [ -d out ]; then
  mkdir out/empty
  printf contents > out/run
  chmod 700 out/run
fi
case "$(cat input.json)" in
  *'"args":["fail"]'*) outcome=3 ;;
  *) outcome=0 ;;
esac
printf '{"schema_version":2,"exit":%s,"document":%s,"text":"hello\\nworld\\u001b"}' "$outcome" "$(cat input.json)" >result.json
"#,
    );
    // --input needs the command's offer to MCP.
    let manifest = repo.join("tools/exporter/plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{text}\n[mcp.publish]\ndescription = \"Publishes.\"\n"),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "offer publish"]);
    lock_command_vendor(&setup);
    let source = setup.root.parent().unwrap().join("lunar-source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("one"), "original").unwrap();
    let dest = setup.root.parent().unwrap().join("output");
    let output = setup
        .lunar()
        .arg("--json")
        .arg("publish")
        .arg("--help")
        .arg("--json")
        .arg(format!("--lunar-dir={}", source.display()))
        .arg(format!("--out={}", dest.display()))
        .args(["first", "--input", r#"{"id":"a","n":[1]}"#])
        .args(["--", "--json", "--vendor-dir", "tail", "--input={}", "--"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let context = json(&output);
    assert_eq!(context["stage"], "command");
    assert_eq!(
        context["command"]["args"],
        serde_json::json!([
            "--help",
            "first",
            "--json",
            "--vendor-dir",
            "tail",
            "--input={}",
            "--"
        ])
    );
    assert_eq!(context["command"]["json"], true);
    assert_eq!(
        context["command"]["input"],
        serde_json::json!({"id": "a", "n": [1]})
    );
    assert_eq!(context["sources"]["lunar"]["dirty"], true);
    assert_eq!(context["sources"]["vendor"]["dir"], "/lunar/src/vendor");
    assert_eq!(context["vendor_index"]["vendor"], "lunar");
    assert!(dest.join("empty").is_dir());
    assert_eq!(fs::read_to_string(dest.join("run")).unwrap(), "contents");
    let failed = dest.with_file_name("failed");
    let output = setup
        .lunar()
        .args(["publish", "fail", "--lunar-dir"])
        .arg(&source)
        .arg("--out")
        .arg(&failed)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(output.stdout, b"hello\nworld\\u{1b}\n");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!failed.exists());
}

#[test]
fn a_vendor_plugin_runs_only_as_locked_and_within_its_repository_level() {
    let sandbox =
        bwrap_or_skip("a_vendor_plugin_runs_only_as_locked_and_within_its_repository_level");
    let setup = Setup::new("vendor-plugin");
    let (repo, first) = vendor_repo(&setup, &[("tools/probe", None)], "");
    // The vendor is trusted, but not for plugins: nothing is locked.
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert_eq!(err["at"], "lunar.lock: plugin probe");
    assert_eq!(
        err["next"],
        serde_json::json!([format!("lunar trust add '{VENDOR_URL}' --plugins sandbox")])
    );
    assert!(!setup.root.join("lunar.lock").exists());
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "plugin = [\n  {{\n    name = \"probe\",\n    commit = \"{first}\",\n    from = \"vendor:lunar\",\n    path = \"tools/probe\",\n    permission = \"sandbox\",\n  }},\n]"
        )),
        "{lock}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    let list = json(&output);
    let probe = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "probe")
        .unwrap();
    assert_eq!(probe["from"], "vendor:lunar");
    assert_eq!(probe["permission"], "sandbox");
    assert!(probe["lock_problem"].is_null());
    // Extracted only for the command: shown at its path in the vendor.
    assert_eq!(probe["dir"], format!("tools/probe at {}", &first[..12]));
    assert_eq!(
        probe["entry_path"],
        format!("tools/probe/run.sh at {}", &first[..12])
    );

    if sandbox {
        let (run, report) = probe_vendor(&setup);
        assert_eq!(run["from"], "vendor:lunar");
        assert_eq!(run["isolation"], "sandbox");
        assert_report(
            &report,
            &[
                ("read_secret", false),
                ("connect_local", false),
                ("write_dist", false),
                ("write_plugin_dir", false),
                ("write_run", true),
                ("env_home", false),
            ],
        );
    }

    // The vendor moves on and asks for the network: without a terminal the lock stays.
    let lock_before = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    let (_, second) = vendor_repo(&setup, &[("tools/probe", Some("network"))], "");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("is over the plugins level"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(setup.root.join("lunar.lock")).unwrap(),
        lock_before
    );
    // The locked commit's plugin still runs as locked.
    if sandbox {
        let (run, _) = probe_vendor(&setup);
        assert_eq!(run["permission"], "sandbox");
    }

    // A lower level in trust.toml stops every command at the start.
    lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", "none"]);
    let output = lunar_json(&setup, &["plugin", "list"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert_eq!(err["at"], "lunar.lock: plugin probe");
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "permission sandbox (from vendor:lunar) is over plugins = \"none\" of {VENDOR_URL}"
        )),
        "{message}"
    );

    // Raised to network, the new commit locks.
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "network"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: lunar.lock plugin probe")
            && stderr.contains("permission network (upgrade from sandbox)"),
        "{stderr}"
    );
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains(&second) && lock.contains("permission = \"network\""),
        "{lock}"
    );

    // A lock entry lowered by hand passes the trust check, but is not what
    // vendor.toml declares at the locked commit: the plugin does not run.
    let lowered = lock.replace("permission = \"network\"", "permission = \"sandbox\"");
    fs::write(setup.root.join("lunar.lock"), &lowered).unwrap();
    let output = setup.run(&mut setup.lunar(), &["probe", "b1"]);
    let err = error(&output, "plugin.not_locked", 4);
    assert!(
        err["message"].as_str().unwrap().contains(
            "with permission sandbox, but vendor.toml declares tools/probe with permission network"
        ),
        "{err}"
    );
    fs::write(setup.root.join("lunar.lock"), &lock).unwrap();

    // A plugin that vendor.toml declares but lunar.lock does not lock never runs.
    let unlocked = lock[..lock.find("plugin = [").unwrap()].to_string();
    fs::write(setup.root.join("lunar.lock"), &unlocked).unwrap();
    let output = setup.lunar().args(["plugin", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("vendor:lunar (not locked)"), "{text}");
    let listed = json(&lunar_json(&setup, &["plugin", "list"]));
    let probe = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "probe")
        .unwrap();
    assert_eq!(probe["available"], false, "{probe}");
    assert!(
        probe["unavailable"]
            .as_str()
            .unwrap()
            .contains("does not run: lunar.lock does not lock it"),
        "{probe}"
    );
    let runs_before = runs(&setup, "probe");
    let output = setup.run(&mut setup.lunar(), &["probe", "b1"]);
    let err = error(&output, "plugin.not_locked", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugin probe of vendor:lunar does not run: lunar.lock does not lock it"),
        "{err}"
    );
    assert_eq!(err["next"], serde_json::json!(["lunar vendor lock"]));
    assert_eq!(
        runs(&setup, "probe"),
        runs_before,
        "a refused run leaves no run directory"
    );
    drop(repo);
}

/// Makes `oems/x` of the vendor repository of `setup` a member vendor
/// that declares the probe plugin at `path` with `permission`, and commits.
fn member_plugin(repo: &Path, path: &str, permission: Option<&str>) -> String {
    fs::create_dir_all(repo.join("oems/x")).unwrap();
    fs::write(
        repo.join("oems/x/vendor.toml"),
        format!(
            "schema = 1\nid = \"lunar-x\"\nname = \"X\"\nnamespace = \"oems/x\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nplugins = [\"{path}\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        ),
    )
    .unwrap();
    let dir = repo.join(path);
    let name = path.rsplit('/').next().unwrap();
    fs::create_dir_all(&dir).unwrap();
    let permission = permission.map_or(String::new(), |p| format!("permission = \"{p}\"\n"));
    fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"{name}\"\n{permission}schema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n"
        ),
    )
    .unwrap();
    executable(&dir.join("run.sh"), PROBE);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "member"]);
    git(repo, &["rev-parse", "HEAD"])
}

#[test]
fn a_member_vendor_plugin_is_locked_with_the_repository_and_capped_by_its_trust() {
    let setup = Setup::new("member-plugin");
    let (repo, _) = vendor_repo(&setup, &[], "members = [\"oems/x\"]\n");
    let commit = member_plugin(&repo, "oems/x/plugins/mprobe", None);
    // The repository's trust entry caps the member's plugin too.
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert_eq!(err["at"], "lunar.lock: plugin mprobe");
    assert!(!setup.root.join("lunar.lock").exists());
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "    name = \"mprobe\",\n    commit = \"{commit}\",\n    from = \"vendor:lunar\",\n    path = \"oems/x/plugins/mprobe\",\n    permission = \"sandbox\","
        )),
        "{lock}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    let list = json(&output);
    let found = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "mprobe")
        .cloned()
        .unwrap_or_else(|| panic!("{list}"));
    assert!(found["lock_problem"].is_null(), "{found}");
    // A raised permission is a trust change: refused without a terminal.
    let before = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    member_plugin(&repo, "oems/x/plugins/mprobe", Some("network"));
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("is over the plugins level"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(setup.root.join("lunar.lock")).unwrap(),
        before
    );
    // A member lists only plugins inside its directory.
    member_plugin(&repo, "plugins/outside", None);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "vendor.manifest_invalid", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugins entry plugins/outside lies outside the member's directory oems/x"),
        "{err}"
    );
}

#[test]
fn no_sandbox_runs_a_vendor_plugin_only_where_trust_allows_host() {
    let setup = Setup::new("no-sandbox-vendor");
    vendor_repo(&setup, &[("tools/probe", None)], "");
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let path = failing_bwrap("no-sandbox-vendor-fake");
    let fake_home = setup.root.parent().unwrap().join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    let secret = fake_home.join("secret");
    fs::write(&secret, "secret").unwrap();
    let args = [
        "--no-sandbox",
        "probe",
        "b1",
        "--",
        secret.to_str().unwrap(),
        "9",
        setup.home.to_str().unwrap(),
        setup.root.to_str().unwrap(),
        "/nonexistent",
        "on-host",
    ];
    // Below host, the switch does not lift the repository's level.
    for level in ["sandbox", "network"] {
        let output = lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", level]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let output = setup.run(setup.lunar().env("PATH", &path), &args);
        let err = error(&output, "trust.unconfirmed", 4);
        assert_eq!(err["at"], "lunar.lock: plugin probe");
        let message = err["message"].as_str().unwrap();
        assert!(
            message.contains(
                "plugin probe (from vendor:lunar) has permission sandbox and this host cannot sandbox it"
            ) && message.contains("setting up uid map: Permission denied")
                && message.contains(&format!("over plugins = \"{level}\" of {VENDOR_URL}")),
            "{message}"
        );
        assert_eq!(
            err["next"],
            serde_json::json!([format!("lunar trust add '{VENDOR_URL}' --plugins host")])
        );
        assert_eq!(
            runs(&setup, "probe"),
            0,
            "a refused run leaves no run directory"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("warning:"),
            "{output:?}"
        );
    }
    // The level is the one the start check admitted: a trust.toml raised
    // while the command runs (here, by the probe) does not count.
    let racing = fresh("no-sandbox-vendor-racing");
    executable(
        &racing.join("bwrap"),
        &format!(
            "#!/bin/sh
sed -i 's/plugins = \"network\"/plugins = \"host\"/' '{}'
echo 'bwrap: setting up uid map: Permission denied' >&2
exit 1
",
            setup.root.join("trust.toml").display()
        ),
    );
    let output = setup.run(
        setup
            .lunar()
            .env("PATH", format!("{}:/usr/bin:/bin", racing.display())),
        &args,
    );
    let err = error(&output, "trust.unconfirmed", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("over plugins = \"network\""),
        "{err}"
    );
    assert!(
        fs::read_to_string(setup.root.join("trust.toml"))
            .unwrap()
            .contains("plugins = \"host\""),
        "the probe raised the level on disk"
    );
    assert_eq!(runs(&setup, "probe"), 0);
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "network"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // Without the switch it is the missing sandbox, whatever the level.
    let output = setup.run(setup.lunar().env("PATH", &path), &args[1..3]);
    error(&output, "plugin.sandbox_unavailable", 1);
    // At host it runs on the host, and run.json says so.
    let output = lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", "host"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = setup.run(
        setup.lunar().env("PATH", &path).env("HOME", &fake_home),
        &args,
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    let run = &document["run"];
    assert_eq!(run["from"], "vendor:lunar");
    assert_eq!(run["permission"], "sandbox");
    assert_eq!(run["isolation"], "host");
    assert_eq!(run["sandbox_skipped"]["requested"], "sandbox");
    let report =
        fs::read_to_string(run_dir(&setup, "probe", &document).join("report.txt")).unwrap();
    let report: Vec<String> = report.lines().map(str::to_string).collect();
    assert_report(&report, &[("read_secret", true), ("env_home", false)]);
}

/// How many run directories the plugin `name` has in dist.
fn runs(setup: &Setup, name: &str) -> usize {
    fs::read_dir(setup.dist().join("plugins").join(name)).map_or(0, |d| d.count())
}

/// Runs the vendor's probe plugin; run.json and the report.
fn probe_vendor(setup: &Setup) -> (serde_json::Value, Vec<String>) {
    let fake_home = setup.root.parent().unwrap().join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    let secret = fake_home.join("secret");
    fs::write(&secret, "secret").unwrap();
    let output = setup.run(
        setup.lunar().env("HOME", &fake_home),
        &[
            "probe",
            "b1",
            "--",
            secret.to_str().unwrap(),
            "9",
            setup.home.to_str().unwrap(),
            setup.root.to_str().unwrap(),
            "/nonexistent",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    let dir = run_dir(setup, "probe", &document);
    let context: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("context.json")).unwrap()).unwrap();
    // The plugin ran from its locked commit, extracted for the run and removed after it.
    let plugin_dir = PathBuf::from(context["plugin"]["dir"].as_str().unwrap());
    assert!(
        plugin_dir.starts_with(setup.home.join("tmp")),
        "{plugin_dir:?}"
    );
    assert!(plugin_dir.ends_with("lunar/tools/probe"), "{plugin_dir:?}");
    assert!(!plugin_dir.exists());
    let report = fs::read_to_string(dir.join("report.txt")).unwrap();
    (
        document["run"].clone(),
        report.lines().map(str::to_string).collect(),
    )
}

/// Rewrites the plugin.toml of `path` in `repo` as a scan plugin whose
/// `unsafe` gate has `codes`, and commits it.
fn write_scan_gates(repo: &Path, path: &str, codes: &[&str]) -> String {
    let name = path.rsplit('/').next().unwrap();
    let codes: Vec<String> = codes.iter().map(|c| format!("\"{c}\"")).collect();
    fs::write(
        repo.join(path).join("plugin.toml"),
        format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  {{ id = \"macro-style\", codes = [], units = \"feature\" }},\n  {{ id = \"unsafe\", codes = [{}], units = \"feature\" }},\n]\n",
            codes.join(", ")
        ),
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "scan gates"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn locked_row(setup: &Setup, name: &str) -> String {
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    let start = lock
        .find(&format!("    name = \"{name}\",\n"))
        .unwrap_or_else(|| panic!("{lock}"));
    let end = lock[start..].find("\n  },\n").unwrap() + start;
    lock[start..end].to_string()
}

#[test]
fn vendor_lock_pins_the_hooks_and_gates_of_a_scan_plugin() {
    let setup = Setup::new("vendor-lock-gates");
    let (repo, _) = vendor_repo(&setup, &[("plugins/lunar-rust", None)], "");
    let first = write_scan_gates(&repo, "plugins/lunar-rust", &["E-RUST"]);
    lock_command_vendor(&setup);
    let row = locked_row(&setup, "lunar-rust");
    assert!(
        row.contains(&first)
            && row.contains("    hooks = [\n      \"scan\",\n    ],\n")
            && row.contains("          id = \"macro-style\",\n")
            && row.contains("          codes = [\n            \"E-RUST\",\n          ],\n          id = \"unsafe\",\n"),
        "{row}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    let list = json(&output);
    let listed = |list: &serde_json::Value| {
        list["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "lunar-rust")
            .unwrap()
            .clone()
    };
    assert!(listed(&list)["lock_problem"].is_null(), "{list}");

    // The vendor drops the code of a gate: the next lock writes the new row.
    let second = write_scan_gates(&repo, "plugins/lunar-rust", &[]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let row = locked_row(&setup, "lunar-rust");
    assert!(
        row.contains(&second) && !row.contains("E-RUST") && row.contains("codes = [],"),
        "{row}"
    );

    // A row that does not pin the gates (written by an older lunar, or
    // edited) does not lock the plugin.
    let lock_path = setup.root.join("lunar.lock");
    let lock = fs::read_to_string(&lock_path).unwrap();
    let gates = lock.find("\n    gates = {").unwrap();
    let end = lock[gates..].find("\n    },").unwrap() + gates + "\n    },".len();
    fs::write(&lock_path, format!("{}{}", &lock[..gates], &lock[end..])).unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    let problem = listed(&json(&output))["lock_problem"].clone();
    assert!(
        problem.as_str().is_some_and(|p| p.contains(
            "lunar.lock locks it with hooks [scan] and gates none, but its plugin.toml at the locked commit declares hooks [scan] and gates {scan: macro-style (feature) [], unsafe (feature) []}"
        )),
        "{problem}"
    );
}

/// Rewrites the plugin.toml of `path` in `repo` as an inspect plugin with
/// the inspect `gates` (TOML inline tables) and the image marker `image`,
/// and commits it.
fn write_inspect_table(repo: &Path, path: &str, gates: &[&str], image: &str) -> String {
    let name = path.rsplit('/').next().unwrap();
    fs::write(
        repo.join(path).join("plugin.toml"),
        format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n{}\n]\n\n[inspect]\ndwarf = {{ symbols = [\"lunar_rust_vh_\"] }}\nmarkers = {{ image = {{ symbols = [\"{image}\"] }}, objects = {{ sections = [\".rodata..lunar_kcfi\"], symbols = [\"lunar_rust_vh_\"] }} }}\n",
            gates.join(",\n")
        ),
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "inspect table"]);
    git(repo, &["rev-parse", "HEAD"])
}

#[test]
fn vendor_lock_pins_the_inspect_gates_and_markers_of_a_plugin() {
    let setup = Setup::new("vendor-lock-inspect");
    let (repo, _) = vendor_repo(&setup, &[("plugins/lunar-rust", None)], "");
    let hooks = "  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\"], units = \"built\" }";
    let legacy = "  { id = \"legacy-list\", codes = [], units = \"image\" }";
    let first = write_inspect_table(
        &repo,
        "plugins/lunar-rust",
        &[hooks, legacy],
        "lunar_rust_vh_",
    );
    lock_command_vendor(&setup);
    let row = locked_row(&setup, "lunar-rust");
    assert!(
        row.contains(&first)
            && row.contains("    hooks = [\n      \"inspect\",\n    ],\n")
            && row.contains("            \"kmi.kcfi_mismatch\",\n")
            && row.contains("          id = \"legacy-list\",\n          units = \"image\",\n")
            && row.contains("    inspect = {\n")
            && row.contains("\".rodata..lunar_kcfi\",")
            && row.contains("\"lunar_rust_vh_\","),
        "{row}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    let listed = |list: &serde_json::Value| {
        list["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "lunar-rust")
            .unwrap()
            .clone()
    };
    assert!(
        listed(&json(&output))["lock_problem"].is_null(),
        "{output:?}"
    );

    // Another image marker: the next lock writes the new row.
    let second = write_inspect_table(&repo, "plugins/lunar-rust", &[hooks, legacy], "__lunar_rs_");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let row = locked_row(&setup, "lunar-rust");
    assert!(
        row.contains(&second) && row.contains("\"__lunar_rs_\","),
        "{row}"
    );

    // A row without the table (written by an older lunar, or edited) does
    // not lock the plugin.
    let lock_path = setup.root.join("lunar.lock");
    let locked = fs::read_to_string(&lock_path).unwrap();
    let table = locked.find("\n    inspect = {").unwrap();
    let end = locked[table..].find("\n    },").unwrap() + table + "\n    },".len();
    fs::write(
        &lock_path,
        format!("{}{}", &locked[..table], &locked[end..]),
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    let problem = listed(&json(&output))["lock_problem"].clone();
    assert!(
        problem.as_str().is_some_and(|p| p.contains("lunar.lock locks it with hooks [inspect] and gates {inspect: hooks (built) [kmi.kcfi_mismatch], legacy-list (image) []}, but its plugin.toml at the locked commit declares hooks [inspect] and gates {inspect: hooks (built) [kmi.kcfi_mismatch], legacy-list (image) []} and [inspect] {dwarf: [lunar_rust_vh_];")),
        "{problem}"
    );

    // Nor does a row with an inspect gate that plugin.toml dropped.
    fs::write(&lock_path, &locked).unwrap();
    write_inspect_table(&repo, "plugins/lunar-rust", &[hooks], "__lunar_rs_");
    let committed = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(&lock_path, locked.replace(&second, &committed)).unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    let problem = listed(&json(&output))["lock_problem"].clone();
    assert!(
        problem.as_str().is_some_and(|p| p.contains("but its plugin.toml at the locked commit declares hooks [inspect] and gates {inspect: hooks (built) [kmi.kcfi_mismatch]} and [inspect]")),
        "{problem}"
    );
}

#[test]
fn vendor_lock_refuses_a_project_plugin_named_like_the_scan_plugin() {
    let setup = Setup::new("vendor-lock-shadowed-scan");
    let (repo, _) = vendor_repo(&setup, &[("plugins/lunar-rust", None)], "");
    write_scan_gates(&repo, "plugins/lunar-rust", &["E-RUST"]);
    // Without hooks of its own, still not a stand-in.
    setup.plugin("lunar-rust", None, PROBE);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"].as_str().unwrap().contains(
            "the project's plugin lunar-rust at"
        ) && err["message"].as_str().unwrap().contains(
            "has the name of plugin lunar-rust of vendor:lunar (plugins/lunar-rust), which answers scan for the Rust runtime"
        ),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_project_plugin_overrides_a_vendor_plugin_of_the_same_name() {
    let setup = Setup::new("vendor-override");
    // The vendor wants host for probe and declares tune twice; the project
    // overrides both names. The vendor is trusted, but not for plugins.
    vendor_repo(
        &setup,
        &[
            ("tools/probe", Some("host")),
            ("a/tune", None),
            ("b/tune", Some("network")),
        ],
        "",
    );
    setup.plugin("probe", Some("host"), PROBE);
    setup.plugin("tune", Some("host"), PROBE);
    // Overridden declarations need no trust and are no conflict: the lock
    // goes ahead without a terminal and locks neither.
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: plugin probe of vendor:lunar (tools/probe) is not used: the project's plugin of that name at")
            && stderr.contains("note: plugin tune of vendor:lunar (a/tune) is not used")
            && stderr.contains("note: plugin tune of vendor:lunar (b/tune) is not used")
            && stderr.contains("(project override)"),
        "{stderr}"
    );
    let result = json(&output)["vendors"][0].clone();
    assert_eq!(result["plugins"], serde_json::json!([]));
    let overridden: Vec<&str> = result["overridden"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    assert_eq!(overridden, ["tools/probe", "a/tune", "b/tune"]);
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(!lock.contains("plugin = ["), "{lock}");
    // Commands start (no host level is demanded) and use the project's.
    let output = setup
        .lunar()
        .args(["--json", "plugin", "list"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let list = json(&output);
    for name in ["probe", "tune"] {
        let found: Vec<&serde_json::Value> = list["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == name)
            .collect();
        assert_eq!(found.len(), 1, "{list}");
        assert_eq!(found[0]["from"], "project");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: plugin probe of vendor:lunar (tools/probe) is not used: the project's plugin of that name at")
            && stderr.contains("(project override)"),
        "{stderr}"
    );
}

#[test]
fn a_locked_row_over_its_level_stops_nothing_once_the_project_overrides_it() {
    let setup = Setup::new("vendor-override-stale");
    vendor_repo(&setup, &[("tools/probe", Some("host"))], "");
    lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", "host"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // The level is lowered: the locked host plugin is over it.
    let trust_toml = setup.root.join("trust.toml");
    let text = fs::read_to_string(&trust_toml).unwrap();
    assert!(text.contains("plugins = \"host\""), "{text}");
    fs::write(
        &trust_toml,
        text.replace("plugins = \"host\"", "plugins = \"sandbox\""),
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    error(&output, "trust.unconfirmed", 4);
    // The project now has its own probe: the vendor's never runs, so its
    // row neither stops the listing nor the lock that removes it.
    setup.plugin("probe", None, PROBE);
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let list = json(&output);
    let probe: Vec<_> = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "probe")
        .collect();
    assert_eq!(probe.len(), 1, "{list}");
    assert_eq!(probe[0]["from"], "project");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(!lock.contains("plugin = ["), "{lock}");
}

#[test]
fn the_confirmation_of_a_vendor_lock_shows_the_overrides() {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipped: no script(1) for a terminal");
        return;
    }
    let setup = Setup::new("vendor-override-tty");
    vendor_repo(
        &setup,
        &[("tools/probe", Some("host")), ("tools/extra", None)],
        "",
    );
    setup.plugin("probe", Some("host"), PROBE);
    // extra needs a confirmation: answer no in a terminal.
    let lunar = setup.lunar();
    let mut line = vec![lunar.get_program().to_string_lossy().into_owned()];
    line.extend(lunar.get_args().map(|a| a.to_string_lossy().into_owned()));
    line.extend(["vendor".to_string(), "lock".to_string()]);
    let quoted: Vec<String> = line
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
        .collect();
    let mut child = Command::new("timeout")
        .args(["60", "script", "-qec", &quoted.join(" "), "/dev/null"])
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env_remove("LUNAR_HOME")
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let note = text
        .find("note: plugin probe of vendor:lunar (tools/probe) is not used")
        .unwrap_or_else(|| panic!("{text}"));
    let table = text.find("lunar.lock changes these sources:").unwrap();
    let question = text.find("[y/N]").unwrap();
    assert!(note < table && table < question, "{text}");
    assert!(text.contains("tools/extra"), "{text}");
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_vendor_plugin_at_the_top_of_the_repository_locks_and_is_found() {
    let setup = Setup::new("vendor-top");
    vendor_repo(&setup, &[("bench", None)], "");
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains("name = \"bench\"") && lock.contains("path = \"bench\""),
        "{lock}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let list = json(&output);
    let bench = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "bench")
        .unwrap();
    assert_eq!(bench["from"], "vendor:lunar");
    assert!(bench["lock_problem"].is_null(), "{bench}");
}

#[test]
fn granting_a_plugin_level_says_what_it_gives() {
    let setup = Setup::new("vendor-levels");
    vendor_repo(
        &setup,
        &[
            ("tools/probe", Some("host")),
            ("tools/tune", Some("network")),
        ],
        "",
    );
    let output = setup
        .lunar()
        .args(["trust", "add", VENDOR_URL, "--plugins", "network"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("(plugins network)")
            && text.contains("note: a network plugin shares the host's network")
            && text.contains("abstract Unix sockets"),
        "{text}"
    );
    let output = setup
        .lunar()
        .args(["trust", "add", VENDOR_URL, "--plugins", "host"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("(plugins host (not isolated))")
            && text.contains("note: a host plugin runs on the host, not isolated"),
        "{text}"
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = setup.lunar().args(["trust", "list"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let probe = text.lines().find(|l| l.contains("probe")).unwrap();
    assert!(
        probe.matches("host (not isolated)").count() == 2,
        "the level and the permission: {text}"
    );
    // trust init grants the level the locked plugins need and says so.
    fs::remove_file(setup.root.join("trust.toml")).unwrap();
    let output = setup.lunar().args(["trust", "init"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let probe = text.lines().find(|l| l.contains("plugin probe")).unwrap();
    assert!(probe.ends_with("host (not isolated)"), "{text}");
    assert!(
        text.contains("note: a host plugin runs on the host, not isolated"),
        "{text}"
    );
}

#[test]
fn a_vendor_plugin_that_cannot_be_extracted_is_left_out_alone() {
    let setup = Setup::new("vendor-broken");
    let (repo, _) = vendor_repo(&setup, &[("tools/probe", None), ("tools/bad", None)], "");
    // The vendor names the link: an escape in its name reaches no terminal.
    std::os::unix::fs::symlink("/etc/passwd", repo.join("tools/bad/link\u{1b}]0;t\u{7}")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "link"]);
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let names: Vec<String> = json(&output)["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"probe".to_string()), "{names:?}");
    assert!(!names.contains(&"bad".to_string()), "{names:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: plugin bad of vendor:lunar (tools/bad) is left out: it cannot be extracted from the locked commit:")
            && stderr.contains("is a symbolic link in the vendor export"),
        "{stderr}"
    );
    assert!(
        stderr.contains("link\\u{1b}]0;t\\u{7}") && !stderr.contains('\u{1b}'),
        "{stderr}"
    );
    // Named on its own, the plugin fails with its cause, not as missing:
    // whole in JSON, escaped for the terminal.
    for args in [
        &["plugin", "show", "bad"][..],
        &["plugin", "run", "bad", "b1"],
    ] {
        let output = lunar_json(&setup, args);
        let err = error(&output, "plugin.not_extracted", 4);
        let message = err["message"].as_str().unwrap();
        assert!(
            message.starts_with(
                "plugin bad of vendor:lunar (tools/bad) cannot be extracted from the locked commit:"
            ) && message.contains("link\u{1b}]0;t\u{7}"),
            "{args:?}: {message}"
        );
        let output = setup.lunar().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("error[plugin.not_extracted]: plugin bad")
                && !stderr.contains('\u{1b}'),
            "{args:?}: {stderr}"
        );
    }
    // `plugin fetch` lists it by name with its error; the others go on.
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let fetched = json(&output)["vendor_plugins"].clone();
    let bad = fetched
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "bad")
        .unwrap_or_else(|| panic!("{fetched}"));
    assert_eq!(bad["error"]["code"], "plugin.not_extracted", "{fetched}");
}

#[test]
fn a_broken_project_plugin_stops_vendor_lock_only_when_the_vendor_declares_plugins() {
    let setup = Setup::new("vendor-own-broken");
    let broken = setup.plugins.join("broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(
        broken.join("plugin.toml"),
        "name = \"broken\"\nschema = [\n",
    )
    .unwrap();
    vendor_repo(&setup, &[], "");
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // A vendor plugin declaration requires reading project manifests to detect overrides.
    vendor_repo(&setup, &[("tools/probe", None)], "");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let message = json(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        message.starts_with(
            "the project's plugins are read to leave out the vendor plugins they override, and one of them is broken; fix or remove it, then lock again: "
        ) && message.contains("broken/plugin.toml"),
        "{message}"
    );
}

#[test]
fn one_plugin_name_from_two_directories_is_a_conflict() {
    let setup = Setup::new("vendor-conflict");
    vendor_repo(
        &setup,
        &[("a/probe", None), ("b/probe", Some("network"))],
        "",
    );
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "network"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.conflict", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message
            .contains("plugin probe is declared more than once: vendor:lunar at a/probe (commit ")
            && message.contains("vendor:lunar at b/probe (commit "),
        "{message}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn vendors_of_vendor_toml_are_not_supported_yet() {
    let setup = Setup::new("vendor-vendors");
    vendor_repo(
        &setup,
        &[],
        "vendors = [{ id = \"base\", url = \"https://example.com/base\", ref = \"main\" }]\n",
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "vendor.manifest_invalid", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("vendors (base) is not supported yet"),
        "{err}"
    );
}

/// The Rust plugin of the vendor Rust plugin tests: its build script tries
/// to reach the TCP port `port` on the host, to write to each of `outside`,
/// into its own target directory, the Cargo home and its package directory
/// in the repository, and records `name=yes|no` lines in the binary, which
/// writes them to report.txt of its run directory. It also records whether
/// `bin/rustdoc` of the sysroot of `RUSTC` is visible (`see_rustdoc`),
/// whether `target/seen` of its package directory is (`see_target`), and
/// leaves a set-id file `setid` in its `OUT_DIR`.
fn rusty_plugin(repo: &Path, port: u16, outside: &[(&str, &Path)]) {
    let dir = repo.join("rusty");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"rusty\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"rusty\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    let writes: String = outside
        .iter()
        .map(|(name, path)| {
            format!(
                "    report.push_str(&format!(\"{name}={{}}\\n\", yes(std::fs::write({:?}, \"x\").is_ok())));\n",
                path.join("escaped-by-build")
            )
        })
        .collect();
    fs::write(
        dir.join("build.rs"),
        format!(
            "fn yes(ok: bool) -> &'static str {{ if ok {{ \"yes\" }} else {{ \"no\" }} }}\n\
             fn main() {{\n\
             \x20   let mut report = String::new();\n\
             \x20   let net = std::net::TcpStream::connect((\"127.0.0.1\", {port})).is_ok();\n\
             \x20   report.push_str(&format!(\"connect_local={{}}\\n\", yes(net)));\n\
             {writes}\
             \x20   let out = std::env::var(\"OUT_DIR\").unwrap();\n\
             \x20   let own = std::fs::write(format!(\"{{out}}/own\"), \"x\").is_ok();\n\
             \x20   report.push_str(&format!(\"write_target={{}}\\n\", yes(own)));\n\
             \x20   for (name, var) in [(\"write_cargo_home\", \"CARGO_HOME\"), (\"write_repo\", \"CARGO_MANIFEST_DIR\")] {{\n\
             \x20       let dir = std::env::var(var).unwrap();\n\
             \x20       let ok = std::fs::write(format!(\"{{dir}}/escaped-by-build\"), \"x\").is_ok();\n\
             \x20       report.push_str(&format!(\"{{name}}={{}}\\n\", yes(ok)));\n\
             \x20   }}\n\
             \x20   let rustc = std::env::var(\"RUSTC\").unwrap();\n\
             \x20   let sysroot = std::path::Path::new(&rustc).parent().unwrap().parent().unwrap();\n\
             \x20   let rustdoc = sysroot.join(\"bin/rustdoc\").exists();\n\
             \x20   report.push_str(&format!(\"see_rustdoc={{}}\\n\", yes(rustdoc)));\n\
             \x20   let package = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n\
             \x20   let target = std::path::Path::new(&package).join(\"target/seen\").exists();\n\
             \x20   report.push_str(&format!(\"see_target={{}}\\n\", yes(target)));\n\
             \x20   use std::os::unix::fs::PermissionsExt;\n\
             \x20   let setid = format!(\"{{out}}/setid\");\n\
             \x20   std::fs::write(&setid, \"x\").unwrap();\n\
             \x20   let _ = std::fs::set_permissions(&setid, std::fs::Permissions::from_mode(0o6755));\n\
             \x20   std::fs::write(format!(\"{{out}}/report.txt\"), report).unwrap();\n\
             }}\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        "fn main() {\n\
         \x20   let out = std::env::var(\"LUNAR_PLUGIN_OUT\").unwrap();\n\
         \x20   std::fs::write(format!(\"{out}/report.txt\"), include_str!(concat!(env!(\"OUT_DIR\"), \"/report.txt\"))).unwrap();\n\
         \x20   std::fs::write(format!(\"{out}/result.json\"), \"{\\\"schema_version\\\": 1, \\\"plugin\\\": \\\"rusty\\\", \\\"build_id\\\": \\\"b1\\\", \\\"status\\\": \\\"passed\\\"}\").unwrap();\n\
         }\n",
    )
    .unwrap();
}

fn listed<'a>(list: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not listed: {list}"))
}

/// A vendor repository of `setup` with the Rust plugin `plugins/rusty`
/// listed, not yet committed.
fn rusty_vendor(setup: &Setup) -> PathBuf {
    let (repo, _) = vendor_repo(setup, &[], "");
    rusty_plugin(&repo.join("plugins"), 9, &[]);
    let dir = repo.join("plugins/rusty");
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
    let vendor_toml = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        vendor_toml.replace("plugins = []", "plugins = [\"plugins/rusty\"]"),
    )
    .unwrap();
    lunar_json(setup, &["trust", "add", VENDOR_URL, "--plugins", "sandbox"]);
    repo
}

#[test]
fn a_committed_target_that_the_export_leaves_out_still_stops_the_lock() {
    let setup = Setup::new("vendor-rust-export-ignore");
    let repo = rusty_vendor(&setup);
    let dir = repo.join("plugins/rusty");
    fs::create_dir_all(dir.join("target")).unwrap();
    fs::write(dir.join("target/seen"), "x").unwrap();
    // git archive leaves it out; the locked tree has it all the same.
    fs::write(
        repo.join(".gitattributes"),
        "plugins/rusty/target export-ignore\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugins/rusty/target: must not be in a plugin directory"),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

/// `rusty_vendor` with a symbolic link in the plugin directory that
/// `export-ignore` leaves out of the export, and `extra` (path, text)
/// files; committed.
fn rusty_vendor_with_ignored_link(setup: &Setup, extra: &[(&str, &str)]) -> PathBuf {
    let repo = rusty_vendor(setup);
    let dir = repo.join("plugins/rusty");
    std::os::unix::fs::symlink("src/main.rs", dir.join("unrelated-link")).unwrap();
    fs::write(
        repo.join(".gitattributes"),
        "plugins/rusty/unrelated-link export-ignore\n",
    )
    .unwrap();
    for (path, text) in extra {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    repo
}

#[test]
fn a_committed_target_stops_the_lock_when_the_plugin_also_has_a_link() {
    let setup = Setup::new("vendor-rust-target-and-link");
    rusty_vendor_with_ignored_link(&setup, &[("plugins/rusty/target/marker", "x")]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugins/rusty/target: must not be in a plugin directory"),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_committed_target_stops_the_lock_when_the_plugin_cannot_be_extracted() {
    let setup = Setup::new("vendor-rust-target-and-exported-link");
    let repo = rusty_vendor(&setup);
    let dir = repo.join("plugins/rusty");
    // The link is exported, so the plugin cannot be extracted; the
    // target is not, and only the locked tree shows it.
    std::os::unix::fs::symlink("src/main.rs", dir.join("unrelated-link")).unwrap();
    fs::create_dir_all(dir.join("target")).unwrap();
    fs::write(dir.join("target/marker"), "x").unwrap();
    fs::write(
        repo.join(".gitattributes"),
        "plugins/rusty/target export-ignore\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugins/rusty/target: must not be in a plugin directory"),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_plugin_whose_link_the_export_leaves_out_is_checked_at_lock() {
    let setup = Setup::new("vendor-rust-ignored-link");
    let repo = rusty_vendor_with_ignored_link(&setup, &[]);
    // A path dependency out of the plugin directory: the extracted
    // snapshot has no link, so it is checked like any other.
    let manifest = repo.join("plugins/rusty/Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace(
            "\n[workspace]\n",
            "\n[dependencies]\nshared = { path = \"../shared\" }\n\n[workspace]\n",
        ),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "shared"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"].as_str().unwrap().contains("plugin rusty"),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_rust_plugin_that_fails_to_extract_for_its_check_stops_the_lock() {
    let setup = Setup::new("vendor-rust-extract-fails");
    let repo = rusty_vendor(&setup);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    // A tar that fails: the check cannot read the plugin, which is no
    // reason to lock it unchecked.
    let bin = setup.root.parent().unwrap().join("failing-bin");
    fs::create_dir_all(&bin).unwrap();
    executable(&bin.join("tar"), "#!/bin/sh\necho broken >&2\nexit 1\n");
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = setup
        .lunar()
        .env("PATH", path)
        .args(["--json", "vendor", "lock"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = json(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(message.contains("plugin rusty"), "{message}");
    assert!(!setup.root.join("lunar.lock").exists());
}

#[test]
fn a_plugin_whose_export_holds_a_link_stops_the_lock() {
    let setup = Setup::new("vendor-rust-exported-link");
    let repo = rusty_vendor(&setup);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lock = setup.root.join("lunar.lock");
    let locked = fs::read(&lock).unwrap();
    // A link that every export holds, and a path dependency out of the
    // plugin directory that only an export without the link shows.
    let dir = repo.join("plugins/rusty");
    std::os::unix::fs::symlink("src/main.rs", dir.join("exported-link")).unwrap();
    let text = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        text.replace(
            "\n[workspace]\n",
            "\n[dependencies]\nshared = { path = \"../shared\" }\n\n[workspace]\n",
        ),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "link"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains("plugin rusty of vendor:lunar")
            && message.contains("plugins/rusty/exported-link")
            && !message.contains("cargo-inputs-"),
        "{err}"
    );
    assert!(
        err["hint"].as_str().unwrap().contains("remove the link"),
        "{err}"
    );
    assert_eq!(fs::read(&lock).unwrap(), locked);
    // A clone whose own attributes leave the link out of its export: the
    // check reads the export and stops at the dependency.
    let info = repo.join(".git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(
        info.join("attributes"),
        "plugins/rusty/exported-link export-ignore\n",
    )
    .unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert!(
        err["message"].as_str().unwrap().contains("../shared"),
        "{err}"
    );
    assert_eq!(fs::read(&lock).unwrap(), locked);
}

#[test]
fn a_plugin_with_a_link_that_fails_to_extract_for_another_reason_stops_the_lock() {
    let setup = Setup::new("vendor-rust-link-extract-fails");
    let repo = rusty_vendor_with_ignored_link(&setup, &[]);
    let manifest = repo.join("plugins/rusty/Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace(
            "\n[workspace]\n",
            "\n[dependencies]\nshared = { path = \"../shared\" }\n\n[workspace]\n",
        ),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "shared"]);
    // A tar that fails stops the lock as a link in the export does: the
    // check could not read the plugin.
    let bin = setup.root.parent().unwrap().join("failing-tar-bin");
    fs::create_dir_all(&bin).unwrap();
    executable(&bin.join("tar"), "#!/bin/sh\necho broken >&2\nexit 1\n");
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = setup
        .lunar()
        .env("PATH", path)
        .args(["--json", "vendor", "lock"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = json(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(message.contains("plugin rusty"), "{message}");
    assert!(!setup.root.join("lunar.lock").exists());
}

/// `plugin fetch --vendor-dir` fetches the Rust plugins with hooks of a
/// vendor working tree, unlocked and read in place, within the level that
/// trust.toml gives the vendor's repository.
#[test]
fn plugin_fetch_with_a_vendor_dir_fetches_the_working_tree_plugins_with_hooks() {
    let sandbox =
        bwrap_or_skip("plugin_fetch_with_a_vendor_dir_fetches_the_working_tree_plugins_with_hooks");
    let setup = Setup::new("vendor-dir-fetch");
    let (repo, _) = vendor_repo(&setup, &[], "");
    let dir = repo.join("plugins/hooked");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"hooked\"\nschema = 1\nversion = \"1\"\nhooks = [\"configure\"]\n\n[entry]\ncargo = \"hooked\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"hooked\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let vendor_toml = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        vendor_toml.replace("plugins = []", "plugins = [\"plugins/hooked\"]"),
    )
    .unwrap();
    let tree = repo.to_str().unwrap();
    let fetch = || lunar_json(&setup, &["plugin", "fetch", "--vendor-dir", tree]);
    // Above the level of trust.toml: not fetched, as a build would not run it.
    let output = fetch();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let fetched = json(&output)["vendor_plugins"].clone();
    assert_eq!(fetched[0]["name"], "hooked", "{fetched}");
    assert_eq!(fetched[0]["commit"], "", "{fetched}");
    assert_eq!(
        fetched[0]["error"]["code"], "plugin.not_locked",
        "{fetched}"
    );
    if !sandbox {
        return;
    }
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = fetch();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetched = json(&output)["vendor_plugins"].clone();
    assert_eq!(fetched.as_array().unwrap().len(), 1, "{fetched}");
    assert!(fetched[0]["error"].is_null(), "{fetched}");
    assert_eq!(fetched[0]["cargo"], "network", "{fetched}");
}

#[test]
fn a_vendor_rust_plugin_is_fetched_by_plugin_fetch_and_builds_offline_in_the_sandbox() {
    let sandbox = bwrap_or_skip(
        "a_vendor_rust_plugin_is_fetched_by_plugin_fetch_and_builds_offline_in_the_sandbox",
    );
    let setup = Setup::new("vendor-rust-plugin");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let outside: [(&str, &Path); 2] = [("write_home", &setup.home), ("write_project", &setup.root)];
    let (repo, _) = vendor_repo(&setup, &[], "");
    rusty_plugin(&repo.join("plugins"), port, &outside);
    let dir = repo.join("plugins/rusty");
    // A package of its own, never a member of a workspace around it.
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // A committed target directory, which the content key would leave out
    // and the build would see: the commit is not locked.
    fs::create_dir_all(dir.join("target")).unwrap();
    fs::write(dir.join("target/seen"), "x").unwrap();
    let vendor_toml = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        vendor_toml.replace("plugins = []", "plugins = [\"plugins/rusty\"]"),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rusty"]);
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert_eq!(err["at"], "plugins/rusty/target", "{err}");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugin rusty of vendor:lunar at ")
            && err["message"]
                .as_str()
                .unwrap()
                .contains("plugins/rusty/target: must not be in a plugin directory"),
        "{err}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
    git(&repo, &["rm", "-q", "-r", "plugins/rusty/target"]);
    git(&repo, &["commit", "-q", "-m", "no target"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let list = json(&lunar_json(&setup, &["plugin", "list"]));
    assert_eq!(listed(&list, "rusty")["entry"], "cargo:rusty");
    assert_eq!(listed(&list, "rusty")["entry_found"], false);
    if !sandbox {
        return;
    }
    // Nothing is fetched by a run: the dependencies come only from
    // `lunar plugin fetch`.
    let output = setup.run(&mut setup.lunar(), &["rusty", "b1"]);
    let err = error(&output, "plugin.not_fetched", 4);
    assert_eq!(err["next"], serde_json::json!(["lunar plugin fetch"]));
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetched = json(&output)["vendor_plugins"].clone();
    assert_eq!(fetched[0]["name"], "rusty", "{fetched}");
    assert!(fetched[0]["error"].is_null(), "{fetched}");
    assert_eq!(fetched[0]["cargo"], "network", "{fetched}");
    // The build runs in the sandbox without network: the plugin directory
    // and the Cargo home are read-only, only the target is writable.
    let output = setup.run(&mut setup.lunar(), &["rusty", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plugin rusty Cargo package rusty in the sandbox without network"),
        "{stderr}"
    );
    let document = json(&output);
    let report =
        fs::read_to_string(run_dir(&setup, "rusty", &document).join("report.txt")).unwrap();
    let report: Vec<String> = report.lines().map(str::to_string).collect();
    assert_report(
        &report,
        &[
            ("connect_local", false),
            ("write_project", false),
            ("write_target", true),
            ("write_cargo_home", false),
            ("write_repo", false),
            ("see_target", false),
        ],
    );
    // The parents of what the sandbox binds are its own tmpfs: nothing
    // written there reached the host.
    for (_, dir) in &outside {
        assert!(!dir.join("escaped-by-build").exists(), "{dir:?}");
    }
    let cargo: Vec<PathBuf> = fs::read_dir(setup.home.join("plugin-cache/vendor"))
        .unwrap()
        .map(|e| e.unwrap().path().join("_cargo"))
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(cargo.len(), 1, "{cargo:?}");
    // Kept by the content of the plugin directory: the second run starts it.
    let output = setup.run(&mut setup.lunar(), &["rusty", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("plugin rusty Cargo package"),
        "{output:?}"
    );
    drop(listener);
}

#[test]
fn a_plugin_run_whose_sandbox_would_see_a_protected_tree_does_not_start() {
    if !bwrap_or_skip("a_plugin_run_whose_sandbox_would_see_a_protected_tree_does_not_start") {
        return;
    }
    let setup = Setup::new("unsafe-run");
    // LUNAR_HOME inside the plugin directory, which the sandbox binds; the
    // entry fails on reading the key it would then see.
    let dir = setup.plugins.join("exposer");
    let home = dir.join("home");
    let key = home.join("keys/k/signing_key.pem");
    let plugin = setup.plugin(
        "exposer",
        None,
        &format!(
            "#!/bin/sh\ncat '{}' && exit 9\nprintf '{{\"schema_version\": 1, \"plugin\": \"exposer\", \"build_id\": \"b1\", \"status\": \"passed\"}}' > \"$LUNAR_PLUGIN_OUT/result.json\"\n",
            key.display()
        ),
    );
    assert_eq!(plugin, dir);
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(&key, "key").unwrap();
    copy_dir(&setup.dist(), &home.join("dist/b1"));
    let output = setup.run(
        Command::new(env!("CARGO_BIN_EXE_lunar"))
            .arg("--project")
            .arg(&setup.root)
            .arg("--home")
            .arg(&home)
            .env_remove("LUNAR_HOME"),
        &["exposer", "b1"],
    );
    let err = error(&output, "plugin.sandbox_unsafe", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "the sandbox of plugin exposer would bind {}, which contains {}, the build keys of LUNAR_HOME",
            dir.display(),
            home.join("keys").display()
        )),
        "{message}"
    );
    // The same plugin runs with LUNAR_HOME beside it.
    fs::remove_dir_all(&home).unwrap();
    let output = setup.run(&mut setup.lunar(), &["exposer", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn locked_rust_plugins_fetch_build_and_run_with_only_their_own_scratch_directories() {
    if !bwrap_or_skip(
        "locked_rust_plugins_fetch_build_and_run_with_only_their_own_scratch_directories",
    ) {
        return;
    }
    let setup = Setup::new("locked-scratch");
    // A vendor Rust plugin with a plan hook, locked: lunar extracts it into
    // its scratch directory and fetches, builds and runs it from there.
    let (repo, _) = vendor_repo(&setup, &[], "");
    let dir = repo.join("plugins/hooky");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"hooky\"\nschema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\ncargo = \"hooky\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"hooky\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        "fn main() {\n\
         \x20   let out = std::env::var(\"LUNAR_PLUGIN_OUT\").unwrap();\n\
         \x20   std::fs::write(format!(\"{out}/result.json\"), \"{\\\"schema_version\\\": 2, \\\"errors\\\": [\\\"hooky ran\\\"]}\").unwrap();\n\
         }\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // A feature for a profile to plan, which runs the vendor's hooks.
    let feature = repo.join("core/a");
    fs::create_dir_all(&feature).unwrap();
    fs::write(
        feature.join("manifest.toml"),
        "name = \"a\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
    )
    .unwrap();
    fs::write(feature.join("README.md"), "# A\n\nA fixture.\n").unwrap();
    fs::write(feature.join("config.toml"), "[enable]\n").unwrap();
    fs::write(feature.join("build.toml"), "").unwrap();
    let vendor_toml = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        vendor_toml.replace("plugins = []", "plugins = [\"plugins/hooky\"]"),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "hooky"]);
    lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // Cold: nothing fetched or built yet. The fetch runs in the network
    // sandbox, which binds the extracted package.
    assert!(!setup.home.join("plugin-cache").exists());
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetched = json(&output);
    assert_eq!(fetched["schema_version"], 2, "{fetched}");
    assert!(fetched.get("repositories").is_none(), "{fetched}");
    assert_eq!(
        fetched["vendor_plugins"][0]["cargo"], "network",
        "{fetched}"
    );
    assert!(fetched["vendor_plugins"][0]["error"].is_null(), "{fetched}");
    // The plan hook builds the vendor plugin offline in the sandbox, then
    // runs it; its answer (an error, which needs no working feature)
    // shows that it ran.
    fs::write(
        setup.root.join("profiles/hooked.toml"),
        "name = \"hooked\"\nsource = \"android14-6.1\"\nfeatures = [{ name = \"core/a\", mode = \"builtin\" }]\n",
    )
    .unwrap();
    let output = lunar_json(&setup, &["build", "hooked", "--plan"]);
    let err = error(&output, "plugin.hook_rejected", 4);
    assert_eq!(
        err["message"], "plugin hooky (vendor:lunar): hooky ran",
        "{err}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plugin hooky Cargo package hooky in the sandbox without network"),
        "{stderr}"
    );
}

#[test]
fn a_host_rust_plugin_fetches_and_builds_on_the_host_outside_the_project() {
    let setup = Setup::new("vendor-plugin-host");
    let (repo, _) = vendor_repo(&setup, &[], "");
    rusty_plugin(&repo.join("plugins"), 9, &[]);
    let dir = repo.join("plugins/rusty");
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // cargo runs outside the plugin directory: a configuration there that
    // names a program for it to run is never read.
    fs::create_dir_all(dir.join(".cargo")).unwrap();
    fs::write(
        dir.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper = \"/nonexistent/repository-wrapper\"\n",
    )
    .unwrap();
    let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        text.replace("schema = 1\n", "permission = \"host\"\nschema = 1\n"),
    )
    .unwrap();
    let vendor_toml = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    fs::write(
        repo.join("vendor.toml"),
        vendor_toml.replace("plugins = []", "plugins = [\"plugins/rusty\"]"),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "host"]);
    lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", "host"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // cargo runs from `/`: a configuration above lunar's working directory
    // that names a program for it to run is never read.
    let above = setup.root.parent().unwrap().join(".cargo");
    fs::create_dir_all(&above).unwrap();
    fs::write(
        above.join("config.toml"),
        "[build]\nrustc-wrapper = \"/nonexistent/above-wrapper\"\n",
    )
    .unwrap();
    // Neither the fetch nor the build writes the user's home (~/.cargo):
    // HOME is an empty directory that must stay empty (rustup still finds
    // its toolchains through RUSTUP_HOME).
    let empty_home = setup.root.parent().unwrap().join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();
    let rustup_home = std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".rustup")
            .into_os_string()
    });
    let output = setup
        .lunar()
        .current_dir(&setup.root)
        .env("HOME", &empty_home)
        .env("RUSTUP_HOME", &rustup_home)
        .args(["--json", "plugin", "fetch"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetched = json(&output)["vendor_plugins"].clone();
    assert!(fetched[0]["error"].is_null(), "{fetched}");
    assert_eq!(fetched[0]["cargo"], "host", "{fetched}");
    let output = setup.run(
        setup
            .lunar()
            .current_dir(&setup.root)
            .env("HOME", &empty_home)
            .env("RUSTUP_HOME", &rustup_home),
        &["rusty", "b1"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plugin rusty Cargo package rusty"),
        "{stderr}"
    );
    assert_eq!(json(&output)["run"]["isolation"], "host", "{output:?}");
    assert_eq!(fs::read_dir(&empty_home).unwrap().count(), 0);
}

#[test]
fn fetch_reads_no_project_plugin_before_it_needs_one() {
    let setup = Setup::new("plugin-fetch-own");
    let dir = setup.plugins.join("broken");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plugin.toml"), "name = \"broken\"\nschema = \n").unwrap();
    // No vendor plugins locked: nothing to fetch.
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetched = json(&output);
    assert_eq!(fetched["schema_version"], 2, "{fetched}");
    assert_eq!(
        fetched["vendor_plugins"],
        serde_json::json!([]),
        "{fetched}"
    );
    assert!(fetched.get("repositories").is_none(), "{fetched}");
    // The broken plugin stops commands that read the project's plugins.
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    // A vendor without features that declares plugins but is not locked
    // is the error, not the broken plugin.
    vendor_repo(&setup, &[], "");
    plugin_vendor(&setup, "extras", &[("tools/extra", None)]);
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    let not_locked = error(&output, "vendor.not_locked", 4);
    assert!(
        not_locked["message"]
            .as_str()
            .unwrap()
            .contains("lunar.lock has no commit for vendor extras; run `lunar vendor lock`"),
        "{not_locked}"
    );
}

#[test]
fn plugin_repositories_in_lunar_toml_say_to_move_them_to_the_vendor_list() {
    let setup = Setup::new("plugin-repos-gone");
    let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        format!("{lunar_toml}repos = [{{ url = \"https://plugins.invalid/org/plugins\", ref = \"main\" }}]\n"),
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    let err = error(&output, "config.invalid", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains("plugins.repos: plugin repositories are no longer supported; move each entry into the vendor list"),
        "{message}"
    );
}

#[test]
fn a_project_plugin_may_not_have_a_cargo_entry() {
    let setup = Setup::new("project-cargo-entry");
    let dir = setup.plugins.join("rusty");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"rusty\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"rusty\"\n",
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let message = json(&output)["error"]["message"].to_string();
    assert!(
        message.contains("only a vendor's plugin may have a cargo entry"),
        "{message}"
    );
}

/// The processes whose command line is `sleep <seconds>`, which the
/// timeout tests use as a marker no other process has.
fn sleepers(seconds: &str) -> Vec<String> {
    let wanted = format!("sleep\0{seconds}\0");
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.parse::<u32>().ok()?;
            let cmdline = fs::read(format!("/proc/{name}/cmdline")).ok()?;
            let state = fs::read_to_string(format!("/proc/{name}/stat")).ok()?;
            let state = state[state.rfind(')')? + 1..]
                .split_whitespace()
                .next()?
                .to_string();
            (cmdline == wanted.as_bytes() && state != "Z").then_some(name)
        })
        .collect()
}

/// An entry that starts a child, a child in a session of its own that keeps
/// stderr open, and a grandchild that leaves the tree when its parent
/// exits, then sleeps itself: everything sleeps `marker` seconds.
fn sleeper(marker: &str) -> String {
    format!(
        "#!/bin/sh\ncat > /dev/null\nsleep {marker} &\nsetsid sleep {marker} >&2 &\n(sleep {marker} &)\necho started >&2\nsleep {marker}\n"
    )
}

/// An entry that exits at once and leaves a worker that holds its stderr.
fn leaver(marker: &str) -> String {
    format!("#!/bin/sh\ncat > /dev/null\nsleep {marker} >&2 &\necho started >&2\n")
}

/// A sleep of about a minute that no other test run uses, so that a
/// broken timeout costs that minute and the left processes are this run's.
fn marker(base: u32) -> String {
    format!("{base}.{}", std::process::id())
}

#[test]
fn a_plugin_out_of_time_is_killed_with_every_process_it_started() {
    let setup = Setup::new("timeout");
    let mut cases = vec![("slow-host", "host", 61), ("left-host", "host", 63)];
    if bwrap_or_skip("a_plugin_out_of_time_is_killed_with_every_process_it_started") {
        cases.push(("slow-sandbox", "sandbox", 62));
    }
    for (name, permission, base) in cases {
        let marker = marker(base);
        let entry = match name.starts_with("left") {
            true => leaver(&marker),
            false => sleeper(&marker),
        };
        setup.plugin(name, Some(permission), &entry);
        let started = Instant::now();
        let output = setup.run_within(
            &mut setup.lunar(),
            &[name, "b1", "--timeout", "2"],
            Duration::from_secs(50),
        );
        let took = started.elapsed().as_secs();
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        assert!(took < 30, "{name}: took {took} s");
        let document = json(&output);
        let run = &document["run"];
        assert_eq!(run["timed_out"], true, "{name}: {run}");
        assert_eq!(run["timeout"], 2, "{name}");
        assert_eq!(run["outcome"], 1, "{name}");
        assert_eq!(run["isolation"], permission, "{name}");
        assert!(
            run["error"]
                .as_str()
                .unwrap()
                .starts_with("the plugin did not finish within its timeout of 2 s"),
            "{name}: {run}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "plugin {name} did not finish within its timeout of 2 s: lunar killed the entry"
            )),
            "{name}: {stderr}"
        );
        assert!(stderr.contains("started"), "{name}: {stderr}");
        // run.json says the same.
        let on_disk: serde_json::Value = serde_json::from_slice(
            &fs::read(run_dir(&setup, name, &document).join("run.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["timed_out"], true);
        let left = sleepers(&marker);
        assert!(left.is_empty(), "{name}: left running: {left:?}");
    }
}

#[test]
fn a_plugin_that_writes_without_end_still_times_out() {
    let setup = Setup::new("timeout-spam");
    setup.plugin(
        "spam",
        Some("host"),
        "#!/bin/sh\ncat > /dev/null\nexec yes spam >&2\n",
    );
    let started = Instant::now();
    let output = setup.run_within(
        &mut setup.lunar(),
        &["spam", "b1", "--timeout", "2"],
        Duration::from_secs(50),
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(output.status.code(), Some(1), "{:?}", output.status);
    let document = json(&output);
    assert_eq!(document["run"]["timed_out"], true, "{}", document["run"]);
}

#[test]
fn the_timeout_comes_from_the_command_line_then_plugin_toml_then_the_default() {
    let setup = Setup::new("timeout-sources");
    let dir = setup.plugin("quick", Some("host"), "#!/bin/sh\nexit 4\n");
    let output = setup.run(&mut setup.lunar(), &["quick", "b1"]);
    let document = json(&output);
    assert_eq!(document["run"]["timeout"], 3600);
    assert_eq!(document["run"]["timed_out"], false);
    let manifest = fs::read_to_string(dir.join("plugin.toml")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        manifest.replace("schema = 1\n", "schema = 1\ntimeout = 1\n"),
    )
    .unwrap();
    let slow = marker(64);
    executable(&dir.join("run.sh"), &sleeper(&slow));
    let output = setup.run_within(
        &mut setup.lunar(),
        &["quick", "b1"],
        Duration::from_secs(50),
    );
    let document = json(&output);
    assert_eq!(document["run"]["timeout"], 1, "{document}");
    assert_eq!(document["run"]["timed_out"], true);
    assert!(sleepers(&slow).is_empty());
    // --timeout wins over plugin.toml: the entry exits within it.
    executable(&dir.join("run.sh"), "#!/bin/sh\nsleep 2\nexit 4\n");
    let output = setup.run(&mut setup.lunar(), &["quick", "b1", "--timeout", "30"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["timeout"], 30);
    assert_eq!(document["run"]["timed_out"], false);
    // Out of range.
    for bad in ["0", "604801", "x"] {
        let output = setup.run(&mut setup.lunar(), &["quick", "b1", "--timeout", bad]);
        assert_eq!(output.status.code(), Some(4), "{bad}: {output:?}");
    }
    fs::write(
        dir.join("plugin.toml"),
        manifest.replace("schema = 1\n", "schema = 1\ntimeout = 0\n"),
    )
    .unwrap();
    let output = setup.run(&mut setup.lunar(), &["quick", "b1"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        json(&output)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timeout 0 must be a number of seconds from 1 to 604800"),
        "{output:?}"
    );
}

#[test]
fn a_new_plugin_runs_in_its_sandbox() {
    let setup = Setup::new("new");
    let output = lunar_json(&setup, &["plugin", "new", "demo"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(
        document["files"],
        serde_json::json!(["plugin.toml", "run.sh"])
    );
    assert_eq!(document["rust"], false);
    assert_eq!(
        document["next"],
        serde_json::json!(["lunar plugin show demo", "lunar plugin run demo <BUILD>"])
    );
    assert!(setup.plugins.join("demo/run.sh").is_file());
    // A second time it refuses, and leaves the plugin alone.
    let output = lunar_json(&setup, &["plugin", "new", "demo"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(json(&output)["error"]["code"], "plugin.exists");
    // The Rust template: a Cargo package whose binary is the entry.
    let output = lunar_json(&setup, &["plugin", "new", "demo-rs", "--rust"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(
        document["files"],
        serde_json::json!(["plugin.toml", "Cargo.toml", ".gitignore", "src/main.rs"])
    );
    // The binary lands where the entry is, from any directory.
    let build = document["next"][0].as_str().unwrap();
    assert!(
        build.starts_with("cargo build --release --manifest-path="),
        "{build}"
    );
    let (manifest, target) = build.split_once(" --target-dir=").unwrap();
    assert!(
        manifest
            .trim_end_matches('\'')
            .ends_with("demo-rs/Cargo.toml"),
        "{build}"
    );
    assert!(
        target.trim_end_matches('\'').ends_with("demo-rs/target"),
        "{build}"
    );
    let output = lunar_json(&setup, &["plugin", "show", "demo-rs"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    if !bwrap_or_skip("a_new_plugin_runs_in_its_sandbox") {
        return;
    }
    let output = setup.run(&mut setup.lunar(), &["demo", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["isolation"], "sandbox");
    assert_eq!(document["run"]["timeout"], 600);
    assert_eq!(document["result"]["status"], "passed");
    assert_eq!(document["result"]["checks"][0]["name"], "build.image");
    // Without an Image the check fails.
    fs::remove_file(setup.dist().join("Image")).unwrap();
    let output = setup.run(&mut setup.lunar(), &["demo", "b1"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(json(&output)["result"]["checks"][0]["actual"], "missing");
}

#[test]
fn a_vendor_key_counts_only_as_locked_and_a_project_plugin_cannot_weaken_it() {
    let setup = Setup::new("vendor-keys");
    let (repo, _) = vendor_repo(&setup, &[], "");
    // A key-only plugin of the vendor and the marked feature its key selects.
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"plugins/force\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    let both = "effects = [\"module_versions_ignored\", \"module_signatures_invalid\"]\n";
    let key = format!(
        "schema = 1\nname = \"force\"\nversion = \"1.0.0\"\n\n[keys.\"unsafe.force\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"force\"]\nsuffix = \"force\"\n{both}since = \"1.0.0\"\n"
    );
    fs::create_dir_all(repo.join("plugins/force")).unwrap();
    fs::write(repo.join("plugins/force/plugin.toml"), &key).unwrap();
    fs::create_dir_all(repo.join("force")).unwrap();
    fs::write(
        repo.join("force/manifest.toml"),
        format!(
            "name = \"Force\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nbranches = [\"android14-6.1\"]\nmodes = [\"builtin\"]\n[preset]\nenable = true\n[unsafe]\nkey = \"force\"\n{both}"
        ),
    )
    .unwrap();
    fs::write(repo.join("force/config.toml"), "[enable]\n").unwrap();
    fs::write(
        repo.join("force/README.md"),
        "# Force\n\nEnable the fixture's unsafe key.\n",
    )
    .unwrap();
    fs::write(repo.join("force/build.toml"), "").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "force key"]);
    fs::write(
        setup.root.join("profiles/fixture-force.toml"),
        "name = \"fixture-force\"\nsource = \"android14-6.1\"\n\n[unsafe]\nforce = true\n",
    )
    .unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(
        lock.contains("name = \"force\"") && lock.contains("permission = \"none\""),
        "{lock}"
    );
    let show =
        |setup: &Setup| lunar_json(setup, &["profile", "show", "--resolved", "fixture-force"]);
    let output = show(&setup);
    assert!(output.status.success(), "{output:?}");
    let shown = json(&output);
    let features: Vec<String> = shown["features"]
        .as_array()
        .unwrap_or_else(|| panic!("{shown}"))
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(features, ["force"]);
    // A plugin that lunar.lock does not lock registers nothing: the key is
    // unknown and the profile does not build, with the way out.
    let start = lock.find("plugin = [").unwrap();
    let end = start + lock[start..].find("\n]\n").unwrap() + 3;
    fs::write(
        setup.root.join("lunar.lock"),
        format!("{}{}", &lock[..start], &lock[end..]),
    )
    .unwrap();
    let err = error(&show(&setup), "config.invalid", 4);
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains("unsafe.force") && message.contains("does not lock that plugin"),
        "{err}"
    );
    assert_eq!(err["next"], serde_json::json!(["lunar vendor lock"]));
    fs::write(setup.root.join("lunar.lock"), &lock).unwrap();
    // A project plugin of the same name replaces the vendor's, but it
    // cannot drop an effect of the feature its key selects.
    fs::create_dir_all(setup.plugins.join("force")).unwrap();
    fs::write(
        setup.plugins.join("force/plugin.toml"),
        key.replace(both, "effects = [\"module_signatures_invalid\"]\n"),
    )
    .unwrap();
    let err = error(&show(&setup), "config.invalid", 4);
    assert!(
        err.to_string().contains("which the key does not declare"),
        "{err}"
    );
    fs::remove_dir_all(setup.plugins.join("force")).unwrap();
    // Two project plugins that register one key conflict in `lunar check
    // --all` and in a profile that writes a key, also when no vendor
    // plugin registers a key.
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    git(&repo, &["commit", "-q", "-am", "no plugins"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    for name in ["twin-a", "twin-b"] {
        fs::create_dir_all(setup.plugins.join(name)).unwrap();
        fs::write(
            setup.plugins.join(name).join("plugin.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\nversion = \"1.0.0\"\ntable = \"tune\"\n\n[keys.\"tune.twin\"]\ntype = \"bool\"\ndescription = \"d\"\nsince = \"1.0.0\"\n"
            ),
        )
        .unwrap();
    }
    let output = lunar_json(&setup, &["check", "--all"]);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let report = json(&output);
    let vendor = &report["sections"][0];
    assert_eq!(vendor["name"], "vendor", "{report}");
    assert!(
        vendor["problems"].as_array().unwrap().iter().any(|p| {
            let message = p["message"].as_str().unwrap();
            p["code"] == "E-VENDOR"
                && message.contains("key tune.twin is registered by plugin twin-a")
                && message.contains("twin-b")
        }),
        "{report}"
    );
    let err = error(&show(&setup), "plugin.key_conflict", 4);
    assert!(err.to_string().contains("twin-b"), "{err}");
    drop(repo);
}

/// The fixture's `text` of lunar.toml with only the lunar vendor: the
/// source repository vendors need local clones that the tests do not have.
fn lunar_vendor_only(text: &str) -> String {
    let start = text.find("\n\n  {\n    id = \"oplus\"").unwrap();
    let end = start + text[start..].find("\n]\n").unwrap();
    format!("{}{}", &text[..start], &text[end..])
}

/// The entry of the requires tests: it reads its context and passes.
const PASSES: &str = r#"#!/bin/sh
cat > stdin.json
printf '{"schema_version": 1, "plugin": "checker", "plugin_version": "1", "build_id": "b1", "status": "passed", "summary": "", "checks": [], "metrics": [], "artifacts": [], "notes": []}' > result.json
"#;

/// Appends `requires` (`[[requires]]` tables) to the plugin.toml in `dir`.
fn add_requires(dir: &Path, requires: &str) {
    let manifest = dir.join("plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, format!("{text}\n{requires}")).unwrap();
}

/// Adds the plain feature `tune` to the vendor repository `repo` and
/// commits it.
fn tune_feature(repo: &Path) {
    let dir = repo.join("tune");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.toml"),
        "name = \"Tune\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nbranches = [\"android14-6.1\"]\nmodes = [\"builtin\"]\n",
    )
    .unwrap();
    fs::write(dir.join("config.toml"), "").unwrap();
    fs::write(dir.join("build.toml"), "").unwrap();
    fs::write(
        dir.join("README.md"),
        "# Tune\n\nA plain feature of the fixture.\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "tune"]);
}

fn write_build_json(setup: &Setup, features: &str) {
    fs::write(
        setup.dist().join("build.json"),
        format!(
            r#"{{"profile": "gki-android14-6.1", "source": "android14-6.1", "kernel_release": "6.1.1-x",
"version": "2026.10.1", "features": {features}}}"#
        ),
    )
    .unwrap();
}

#[test]
fn plugin_requires_are_judged_and_kept() {
    let setup = Setup::new("requires");
    let (repo, _) = vendor_repo(&setup, &[("plugins/vhelper", None)], "");
    tune_feature(&repo);
    lock_command_vendor(&setup);
    // A checker that needs core/info active in the build it runs against
    // and does more when a plugin is there.
    let checker = setup.plugin("checker", Some("host"), PASSES);
    add_requires(
        &checker,
        "[[requires]]\nfeature = \"tune\"\n\n[[requires]]\nplugin = \"extra\"\noptional = true\nenables = \"Extra checks\"\n",
    );
    // Without a build the feature is decided at build time: the checker is
    // available, and what the missing plugin enables is off.
    let shown = json(&lunar_json(&setup, &["plugin", "show", "checker"]));
    assert_eq!(shown["available"], true, "{shown}");
    assert!(shown["requires"][0]["met"].is_null(), "{shown}");
    assert_eq!(shown["requires"][1]["met"], false, "{shown}");
    assert_eq!(shown["requires"][1]["enables"], "Extra checks", "{shown}");
    let output = lunar_json(&setup, &["plugin", "list"]);
    let listed_checker = listed(&json(&output), "checker").clone();
    assert_eq!(listed_checker["available"], true, "{listed_checker}");
    let notes = String::from_utf8_lossy(&output.stderr);
    assert!(
        notes.contains("plugin checker: \"Extra checks\" is off: needs plugin extra")
            && notes
                .contains("plugin checker: decided at build time: the plugin needs feature tune"),
        "{notes}"
    );
    // The build of the fixture was recorded before lunar said which
    // features are active: the checker does not run against it.
    let err = error(
        &setup.run(&mut setup.lunar(), &["checker", "b1"]),
        "plugin.dependency_unmet",
        4,
    );
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("build b1 was recorded before lunar said which features are active"),
        "{err}"
    );
    write_build_json(&setup, r#"[{"name": "tune", "active": false}]"#);
    let err = error(
        &setup.run(&mut setup.lunar(), &["checker", "b1"]),
        "plugin.dependency_unmet",
        4,
    );
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("needs feature tune: feature tune is not active in build b1"),
        "{err}"
    );
    assert!(!setup.dist().join("plugins/checker").exists());
    // Active, it runs, and its context carries the judgement.
    write_build_json(&setup, r#"[{"name": "tune", "active": true}]"#);
    let output = setup.run(&mut setup.lunar(), &["checker", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let context: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(run_dir(&setup, "checker", &json(&output)).join("context.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(context["requires"][0]["met"], true, "{context}");
    assert_eq!(context["requires"][1]["met"], false, "{context}");
    assert!(
        context["requires"][1]["why"]
            .as_str()
            .unwrap()
            .contains("no plugin named extra"),
        "{context}"
    );
    // With the optional plugin there, it is met by the project's plugin.
    setup.plugin("extra", Some("host"), PASSES);
    let shown = json(&lunar_json(&setup, &["plugin", "show", "checker"]));
    assert_eq!(shown["requires"][1]["met"], true, "{shown}");
    assert_eq!(shown["requires"][1]["from"], "project", "{shown}");
    // A plugin with hooks needs what its hard entries name at every build,
    // also one that runs no hook stage.
    let hook = setup.plugin("hook", Some("sandbox"), PASSES);
    let manifest = fs::read_to_string(hook.join("plugin.toml")).unwrap();
    fs::write(
        hook.join("plugin.toml"),
        manifest.replace("[entry]", "hooks = [\"plan\"]\n\n[entry]"),
    )
    .unwrap();
    add_requires(&hook, "[[requires]]\nplugin = \"helper\"\n");
    fs::write(
        setup.root.join("profiles/fixture-empty.toml"),
        "name = \"fixture-empty\"\nsource = \"android14-6.1\"\n",
    )
    .unwrap();
    let err = error(
        &lunar_json(&setup, &["build", "fixture-empty", "--plan"]),
        "plugin.dependency_unmet",
        4,
    );
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugin hook (project) needs plugin helper: no plugin named helper"),
        "{err}"
    );
    let shown = json(&lunar_json(&setup, &["plugin", "show", "hook"]));
    assert_eq!(shown["available"], false, "{shown}");
    setup.plugin("helper", Some("host"), PASSES);
    let output = lunar_json(&setup, &["build", "fixture-empty", "--plan"]);
    assert!(output.status.success(), "{output:?}");
    drop(repo);
}

#[test]
fn a_vendor_plugin_requires_only_what_its_vendor_may() {
    let setup = Setup::new("requires-vendor");
    let (repo, _) = vendor_repo(&setup, &[("plugins/vhelper", None)], "");
    // A vendor's plugin cannot name a project's plugin or a feature the
    // vendor source does not have; nothing is locked.
    add_requires(
        &repo.join("plugins/vhelper"),
        "[[requires]]\nplugin = \"mine\"\n\n[[requires]]\nfeature = \"tune/nope\"\noptional = true\nenables = \"Tuning checks\"\n",
    );
    git(&repo, &["commit", "-q", "-am", "requires"]);
    setup.plugin("mine", Some("host"), PASSES);
    let err = error(
        &lunar_json(&setup, &["vendor", "lock"]),
        "plugin.dependency_invalid",
        4,
    );
    let message = err.to_string();
    assert!(
        message.contains("E-PLUGIN-DEP vendor lunar: plugin vhelper: requires plugin mine, which neither vendor lunar nor a vendor it requires declares")
            && message.contains("requires feature tune/nope, which is not a feature of the vendor source"),
        "{err}"
    );
    assert!(
        !setup.root.join("lunar.lock").exists()
            || !fs::read_to_string(setup.root.join("lunar.lock"))
                .unwrap()
                .contains("vhelper")
    );
    let output = lunar_json(&setup, &["vendor", "check"]);
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        report.contains("E-PLUGIN-DEP") && report.contains("requires plugin mine"),
        "{report}"
    );
    // A shadowed declaration that cannot be read does not stop a lock
    // whose plugins have no requires.
    fs::write(repo.join("plugins/vhelper/plugin.toml"), "not toml [").unwrap();
    git(&repo, &["commit", "-q", "-am", "broken"]);
    setup.plugin("vhelper", Some("host"), PASSES);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    drop(repo);
}

/// A vendor without features `id` next to the project of `setup` (its
/// vendor.toml has no namespace), listed in lunar.toml without ref and
/// trusted up to sandbox plugins; each of `plugins` (`(path, permission)`)
/// is the probe. Returns the clone and its commit.
fn plugin_vendor(setup: &Setup, id: &str, plugins: &[(&str, Option<&str>)]) -> (PathBuf, String) {
    let repo = setup.root.parent().unwrap().join(id);
    let url = format!("git@git.example.com:{id}");
    if !repo.join(".git").exists() {
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
        fs::write(
            setup.root.join("lunar.toml"),
            lunar_toml.replacen(
                "vendor = [\n",
                &format!(
                    "vendor = [\n  {{ id = \"{id}\", local = \"../{id}\", url = \"{url}\" }},\n"
                ),
                1,
            ),
        )
        .unwrap();
        let output = lunar_json(setup, &["trust", "add", &url, "--plugins", "sandbox"]);
        assert!(output.status.success(), "{output:?}");
    }
    let list: Vec<String> = plugins.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    fs::write(
        repo.join("vendor.toml"),
        format!(
            "schema = 1\nid = \"{id}\"\nname = \"Extras\"\nvisibility = \"public\"\nplugins = [{}]\nlicense = {{ spdx = \"Apache-2.0\" }}\n",
            list.join(", ")
        ),
    )
    .unwrap();
    for (path, permission) in plugins {
        let dir = repo.join(path);
        let name = path.rsplit('/').next().unwrap();
        fs::create_dir_all(&dir).unwrap();
        let permission = permission.map_or(String::new(), |p| format!("permission = \"{p}\"\n"));
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\n{permission}schema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n"
            ),
        )
        .unwrap();
        executable(&dir.join("run.sh"), PROBE);
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "plugins"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    (repo, commit)
}

/// The script of a command that reads the plugins source: its document is
/// the context, and the plugin directories laid out under the source.
const SHOW_PLUGINS: &str = r#"#!/bin/sh
set -eu
cat > input.json
if grep -q '"plugins":\[{"dir":null' input.json; then
  test ! -e /lunar/src/plugins
  tools=none
else
  test -f /lunar/src/plugins/vendor.toml
  tools=$(ls /lunar/src/plugins/tools | tr '\n' ' ')
fi
printf '{"schema_version":2,"exit":0,"document":{"context":%s,"tools":"%s"},"text":"ok"}' "$(cat input.json)" "$tools" >result.json
"#;

#[test]
fn the_plugins_source_lays_out_at_most_one_vendor_without_features() {
    let setup = Setup::new("command-plugins-source");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor", "plugins"]"#,
        SHOW_PLUGINS,
    );
    let (one, one_commit) = plugin_vendor(&setup, "extras-a", &[("tools/a-tool", None)]);
    let (two, _) = plugin_vendor(&setup, "extras-b", &[("tools/b-tool", None)]);
    lock_command_vendor(&setup);

    // The selection is checked before anything runs.
    let refused = |args: &[&str], message: &str| {
        let output = lunar_json(&setup, args);
        let error = error(&output, "cli.argument_invalid", 4);
        assert!(
            error["message"].as_str().unwrap().contains(message),
            "{args:?}: {error}"
        );
    };
    let one_dir = format!("--plugins-dir={}", one.display());
    let two_dir = format!("--plugins-dir={}", two.display());
    refused(
        &["publish", "--plugins", "extras-a", &two_dir],
        "but the selected vendor without features is extras-a",
    );
    refused(
        &["publish", &one_dir],
        "none is selected (several vendors without features",
    );
    refused(
        &["publish", "--plugins", "extras-c"],
        "lunar.toml has no vendor without features",
    );
    refused(
        &["publish", "--plugins", "lunar"],
        "lunar.toml has no vendor without features",
    );
    let feature_tree = format!("--plugins-dir={}", repo.display());
    refused(
        &["publish", "--plugins", "extras-a", &feature_tree],
        "the tree is a vendor with features",
    );
    if !bwrap_or_skip("the_plugins_source_lays_out_at_most_one_vendor_without_features") {
        return;
    }
    // Two vendors without features and no --plugins: the command runs,
    // with the source unavailable and nothing laid out.
    let output = lunar_json(&setup, &["publish"]);
    assert!(output.status.success(), "{output:?}");
    let document = json(&output);
    let plugins = &document["context"]["sources"]["plugins"];
    assert_eq!(plugins.as_array().unwrap().len(), 1, "{plugins}");
    assert_eq!(
        plugins[0]["unavailable"],
        "several vendors without features: name one with --plugins"
    );
    assert_eq!(document["tools"], "none");
    // With --plugins, only the selected vendor at its locked commit.
    let output = lunar_json(&setup, &["publish", "--plugins", "extras-a"]);
    assert!(output.status.success(), "{output:?}");
    let document = json(&output);
    let plugins = &document["context"]["sources"]["plugins"];
    assert_eq!(plugins.as_array().unwrap().len(), 1, "{plugins}");
    assert_eq!(plugins[0]["id"], "extras-a");
    assert_eq!(plugins[0]["url"], "git@git.example.com:extras-a");
    assert_eq!(plugins[0]["commit"], one_commit.as_str());
    assert_eq!(plugins[0]["dir"], "/lunar/src/plugins");
    assert_eq!(document["tools"], "a-tool ");
    // --plugins-dir replaces the selected vendor's tree.
    let output = lunar_json(&setup, &["publish", "--plugins", "extras-a", &one_dir]);
    assert!(output.status.success(), "{output:?}");
    let plugins = &json(&output)["context"]["sources"]["plugins"];
    assert_eq!(plugins[0]["dirty"], true, "{plugins}");
    assert_eq!(
        plugins[0]["path"],
        one.canonicalize().unwrap().display().to_string()
    );

    // A command that does not read the plugins source takes neither option.
    write_command(&repo, "tools/exporter", r#"["vendor"]"#, SHOW_PLUGINS);
    let text = fs::read_to_string(repo.join("tools/exporter/plugin.toml")).unwrap();
    let start = text
        .find("commands = [\"publish\"]\nreads = [\"vendor\", \"plugins\"]\n")
        .unwrap();
    let end = start + "commands = [\"publish\"]\nreads = [\"vendor\", \"plugins\"]\n".len();
    fs::write(
        repo.join("tools/exporter/plugin.toml"),
        format!("{}{}", &text[..start], &text[end..]),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "read only the vendor"]);
    lock_command_vendor(&setup);
    refused(
        &["publish", "--plugins", "extras-a"],
        "--plugins: plugin exporter does not read the plugins source",
    );
    refused(
        &["publish", &one_dir],
        "--plugins-dir: plugin exporter does not read the plugins source",
    );
}

#[test]
fn the_plugins_source_is_checked_as_it_is_laid_out() {
    let setup = Setup::new("command-plugins-staged");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor", "plugins"]"#,
        SHOW_PLUGINS,
    );
    plugin_vendor(&setup, "extras-a", &[("tools/a-tool", None)]);
    lock_command_vendor(&setup);
    if !bwrap_or_skip("the_plugins_source_is_checked_as_it_is_laid_out") {
        return;
    }
    // A working tree whose vendor.toml git ignores: it is valid on disk,
    // but the tree laid out for the command has none.
    let tree = setup.root.parent().unwrap().join("ignored-tree");
    fs::create_dir_all(tree.join("tools/a-tool")).unwrap();
    git(&tree, &["init", "-q", "-b", "main"]);
    fs::write(tree.join(".gitignore"), "vendor.toml\n").unwrap();
    fs::write(
        tree.join("vendor.toml"),
        "schema = 1\nid = \"extras-a\"\nname = \"Extras\"\nvisibility = \"public\"\nplugins = [\"tools/a-tool\"]\nlicense = { spdx = \"Apache-2.0\" }\n",
    )
    .unwrap();
    fs::write(tree.join("tools/a-tool/README"), "a\n").unwrap();
    let dir = format!("--plugins-dir={}", tree.display());
    let output = lunar_json(&setup, &["publish", "--plugins", "extras-a", &dir]);
    let error = error(&output, "cli.argument_invalid", 4);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("as laid out for the command: cannot read vendor.toml"),
        "{error}"
    );
}

#[test]
fn the_vendor_index_of_a_command_comes_from_the_tree_laid_out() {
    let setup = Setup::new("command-vendor-staged");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nset -eu\ncat > input.json\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":%s,\"text\":\"ok\"}' \"$(cat input.json)\" >result.json\n",
    );
    lock_command_vendor(&setup);
    if !bwrap_or_skip("the_vendor_index_of_a_command_comes_from_the_tree_laid_out") {
        return;
    }
    // A feature in a directory that git ignores is not laid out, so the
    // index the command gets must not list it either.
    fs::write(repo.join(".gitignore"), "hidden/\n").unwrap();
    let feature = repo.join("hidden/ghost");
    fs::create_dir_all(&feature).unwrap();
    fs::write(
        feature.join("manifest.toml"),
        "name = \"ghost\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
    )
    .unwrap();
    fs::write(
        feature.join("config.toml"),
        "[enable]\ndescription = \"A fixture.\"\n",
    )
    .unwrap();
    fs::write(feature.join("build.toml"), "").unwrap();
    let dir = format!("--vendor-dir={}", repo.display());
    let output = lunar_json(&setup, &["publish", &dir]);
    assert!(output.status.success(), "{output:?}");
    let context = json(&output);
    let features = context["vendor_index"]["features"].to_string();
    assert!(!features.contains("ghost"), "{features}");
}

#[test]
fn the_vendor_source_of_a_command_is_checked_as_it_is_laid_out() {
    let setup = Setup::new("command-vendor-staged-id");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nset -eu\ncat > input.json\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":%s,\"text\":\"ok\"}' \"$(cat input.json)\" >result.json\n",
    );
    lock_command_vendor(&setup);
    if !bwrap_or_skip("the_vendor_source_of_a_command_is_checked_as_it_is_laid_out") {
        return;
    }
    // Another vendor's vendor.toml checked out while the tree is laid
    // out: the git that lists the tree's files swaps it first.
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let bin = setup.root.parent().unwrap().join("swapping-bin");
    fs::create_dir_all(&bin).unwrap();
    let manifest = repo.join("vendor.toml");
    let other = fs::read_to_string(&manifest)
        .unwrap()
        .replace("id = \"lunar\"", "id = \"other\"");
    fs::write(bin.join("other.toml"), other).unwrap();
    executable(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = ls-files ]; then cp {:?} {:?}; fi\ndone\nexec {} \"$@\"\n",
            bin.join("other.toml"),
            manifest,
            real_git.trim()
        ),
    );
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let dir = format!("--vendor-dir={}", repo.display());
    let output = setup
        .lunar()
        .env("PATH", path)
        .args(["--json", "publish", &dir])
        .output()
        .unwrap();
    let error = error(&output, "vendor.manifest_invalid", 4);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("as laid out for the command"), "{error}");
    assert!(message.contains("\"other\""), "{error}");
}

#[test]
fn the_plugins_source_uses_only_a_locked_vendor_without_features() {
    let setup = Setup::new("command-plugins-source-locked");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor", "plugins"]"#,
        SHOW_PLUGINS,
    );
    lock_command_vendor(&setup);
    // A vendor without features that lunar.lock does not lock, the only
    // one of lunar.toml (it declares no plugins yet, so commands still
    // find theirs): not selected for being alone.
    let (one, _) = plugin_vendor(&setup, "extras-a", &[]);
    let one_dir = format!("--plugins-dir={}", one.display());
    let output = lunar_json(&setup, &["publish", &one_dir]);
    let refused = error(&output, "cli.argument_invalid", 4);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("none is selected (lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`)"),
        "{refused}"
    );
    if !bwrap_or_skip("the_plugins_source_uses_only_a_locked_vendor_without_features") {
        return;
    }
    let output = lunar_json(&setup, &["publish"]);
    assert!(output.status.success(), "{output:?}");
    let document = json(&output);
    let plugins = &document["context"]["sources"]["plugins"];
    assert_eq!(plugins.as_array().unwrap().len(), 1, "{plugins}");
    assert_eq!(
        plugins[0]["unavailable"],
        "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`",
        "{plugins}"
    );
    assert_eq!(document["tools"], "none");
    // Locked, it is selected; a second vendor that the lock does not have
    // does not count.
    let (_, one_commit) = plugin_vendor(&setup, "extras-a", &[("tools/a-tool", None)]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    plugin_vendor(&setup, "extras-b", &[]);
    let output = lunar_json(&setup, &["publish"]);
    assert!(output.status.success(), "{output:?}");
    let document = json(&output);
    let plugins = &document["context"]["sources"]["plugins"];
    assert_eq!(plugins.as_array().unwrap().len(), 1, "{plugins}");
    assert_eq!(plugins[0]["id"], "extras-a", "{plugins}");
    assert_eq!(plugins[0]["commit"], one_commit.as_str());
    assert_eq!(document["tools"], "a-tool ");
}

#[test]
fn a_tree_without_features_is_no_vendor_source() {
    let setup = Setup::new("plugin-tree-no-vendor-source");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    // The command would fail if it ran.
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nexit 1\n",
    );
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/extra", None)]);
    lock_command_vendor(&setup);
    let tree = format!("--vendor-dir={}", extras.display());
    let not_a_source = "a vendor without features is not a vendor source; list it in the vendor list of lunar.toml";
    for args in [
        &["build", "gki-android14-6.1-modules", "--plan", &tree][..],
        &["vendor", "check", &tree],
        &["vendor", "bless", &tree],
        &["allow", "list", &tree],
        &["check", "--all", "--offline", &tree],
        &["publish", &tree],
    ] {
        let output = lunar_json(&setup, args);
        let refused = error(&output, "vendor.manifest_invalid", 4);
        assert!(
            refused["message"].as_str().unwrap().contains(not_a_source),
            "{args:?}: {refused}"
        );
    }
    // A feature tree of another ID is refused the same way.
    let other = setup.root.parent().unwrap().join("other");
    copy_dir(&repo, &other);
    let text = fs::read_to_string(other.join("vendor.toml")).unwrap();
    fs::write(
        other.join("vendor.toml"),
        text.replace("id = \"lunar\"", "id = \"other\""),
    )
    .unwrap();
    let output = lunar_json(
        &setup,
        &[
            "vendor",
            "check",
            &format!("--vendor-dir={}", other.display()),
        ],
    );
    let refused = error(&output, "vendor.manifest_invalid", 4);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("id \"other\" does not match the vendor \"lunar\" of lunar.toml"),
        "{refused}"
    );

    // With the lunar entry's local clone at the plugin tree, `vendor show`
    // reports the error on that entry and shows the vendor without
    // features as it is.
    copy_dir(&extras, &setup.root.parent().unwrap().join("extras-copy"));
    let text = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        text.replace("local = \"../vendor\"", "local = \"../extras-copy\""),
    )
    .unwrap();
    let output = lunar_json(&setup, &["vendor", "show"]);
    assert!(output.status.success(), "{output:?}");
    let shown = json(&output);
    let entry = |id: &str| {
        shown["vendors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(entry("lunar")["error"], not_a_source);
    assert!(entry("lunar")["manifest"].is_null());
    let extras = entry("extras");
    assert!(extras["error"].is_null(), "{extras}");
    assert_eq!(extras["manifest"]["features"], false);
    assert_eq!(
        extras["manifest"]["plugins"],
        serde_json::json!(["tools/extra"])
    );
    let output = setup.lunar().args(["vendor", "show"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("(without features)"), "{text}");
    assert!(text.contains(&format!("error: {not_a_source}")), "{text}");
}

#[test]
fn a_vendor_without_features_brings_its_locked_plugins_with_its_own_origin() {
    let setup = Setup::new("plugin-vendor-origin");
    vendor_repo(&setup, &[("tools/probe", None)], "");
    let (extras, first) = plugin_vendor(&setup, "extras", &[("tools/extra", None)]);
    // Not locked yet: commands that use the lock say to lock it.
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["plugin", "list"]);
    let not_locked = error(&output, "vendor.not_locked", 4);
    assert!(
        not_locked["message"]
            .as_str()
            .unwrap()
            .contains("vendor extras"),
        "{not_locked}"
    );
    // Locking twice keeps the plugins of every vendor.
    for _ in 0..2 {
        let output = lunar_json(&setup, &["vendor", "lock"]);
        assert!(output.status.success(), "{output:?}");
        let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
        for from in ["vendor:lunar", "vendor:extras"] {
            assert!(
                lock.contains(&format!("from = \"{from}\",\n    path")),
                "{from}: {lock}"
            );
        }
    }
    let list = json(&lunar_json(&setup, &["plugin", "list"]));
    let extra = listed(&list, "extra");
    assert_eq!(extra["from"], "vendor:extras", "{extra}");
    let shown = json(&lunar_json(&setup, &["plugin", "show", "extra"]));
    assert_eq!(shown["from"], "vendor:extras", "{shown}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(lock.contains(&format!("commit = \"{first}\"")), "{lock}");
    // A later commit of its main changes nothing until it is locked again.
    let text = fs::read_to_string(extras.join("tools/extra/plugin.toml")).unwrap();
    fs::write(
        extras.join("tools/extra/plugin.toml"),
        text.replace("version = \"1\"", "version = \"2\""),
    )
    .unwrap();
    git(&extras, &["commit", "-q", "-am", "version 2"]);
    let shown = json(&lunar_json(&setup, &["plugin", "show", "extra"]));
    assert_eq!(shown["manifest"]["version"], "1", "{shown}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let shown = json(&lunar_json(&setup, &["plugin", "show", "extra"]));
    assert_eq!(shown["manifest"]["version"], "2", "{shown}");
    // Its url is its own: another url in lunar.toml is a lock mismatch.
    let text = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        text.replace(
            "\"git@git.example.com:extras\"",
            "\"git@git.example.com:extras-moved\"",
        ),
    )
    .unwrap();
    let output = lunar_json(
        &setup,
        &["trust", "add", "https://git.example.com/extras-moved"],
    );
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["plugin", "list"]);
    error(&output, "vendor.lock_mismatch", 4);
}

#[test]
fn one_plugin_name_from_two_vendors_is_a_conflict_that_the_project_can_override() {
    let setup = Setup::new("plugin-vendor-conflict");
    vendor_repo(&setup, &[("tools/same", None)], "");
    plugin_vendor(&setup, "extras", &[("other/same", None)]);
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let conflict = error(&output, "trust.conflict", 4);
    let message = conflict["message"].as_str().unwrap();
    for declarer in ["vendor:lunar at tools/same", "vendor:extras at other/same"] {
        assert!(message.contains(declarer), "{message}");
    }
    assert!(
        !setup.root.join("lunar.lock").exists()
            || !fs::read_to_string(setup.root.join("lunar.lock"))
                .unwrap()
                .contains("vendor:extras")
    );
    // The project's plugin of that name wins over both, with a note.
    setup.plugin("same", None, PROBE);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for from in ["vendor:lunar", "vendor:extras"] {
        assert!(
            stderr.contains(&format!("plugin same of {from}"))
                && stderr.contains("project override"),
            "{stderr}"
        );
    }
}

#[test]
fn command_providers_of_two_vendors_conflict_and_each_must_be_readable() {
    let setup = Setup::new("command-plugin-vendor-providers");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nexit 1\n",
    );
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/second", None)]);
    write_command(
        &extras,
        "tools/second",
        r#"["plugins"]"#,
        "#!/bin/sh\nexit 1\n",
    );
    lock_command_vendor(&setup);
    let output = lunar_json(&setup, &["publish"]);
    let conflict = error(&output, "trust.conflict", 4);
    let message = conflict["message"].as_str().unwrap();
    for provider in ["exporter (vendor:lunar)", "second (vendor:extras)"] {
        assert!(message.contains(provider), "{message}");
    }
    // The locked commit of the vendor without features gone from its
    // clone: its provider cannot be read, and the lookup says so.
    let fresh = setup.root.parent().unwrap().join("extras-fresh");
    fs::create_dir_all(&fresh).unwrap();
    git(&fresh, &["init", "-q", "-b", "main"]);
    git(
        &fresh,
        &["commit", "-q", "--allow-empty", "-m", "other history"],
    );
    fs::remove_dir_all(&extras).unwrap();
    fs::rename(&fresh, &extras).unwrap();
    let output = lunar_json(&setup, &["publish"]);
    let unreadable = error(&output, "plugin.not_extracted", 4);
    assert!(
        unreadable["message"]
            .as_str()
            .unwrap()
            .contains("plugin second"),
        "{unreadable}"
    );
}

#[test]
fn a_vendor_without_features_is_locked_only_within_trust() {
    let setup = Setup::new("plugin-vendor-trust");
    vendor_repo(&setup, &[], "");
    plugin_vendor(&setup, "extras", &[("tools/extra", None)]);
    // Without its trust entry nothing is locked.
    let trust = fs::read_to_string(setup.root.join("trust.toml")).unwrap();
    let entry = "  {\n    plugins = \"sandbox\",\n    url = \"git.example.com/extras\",\n  },\n";
    assert!(trust.contains(entry), "{trust}");
    fs::write(setup.root.join("trust.toml"), trust.replace(entry, "")).unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let refused = error(&output, "trust.unconfirmed", 4);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("git.example.com/extras"),
        "{refused}"
    );
    assert!(!setup.root.join("lunar.lock").exists());
    // Trusted as a source but not for plugins: its plugin is over the cap.
    let output = lunar_json(&setup, &["trust", "add", "https://git.example.com/extras"]);
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    error(&output, "trust.unconfirmed", 4);
    assert!(!setup.root.join("lunar.lock").exists());
    let output = lunar_json(
        &setup,
        &[
            "trust",
            "add",
            "https://git.example.com/extras",
            "--plugins",
            "sandbox",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    assert!(lock.contains("from = \"vendor:extras\""), "{lock}");
}

#[test]
fn plugin_fetch_reports_a_plugin_of_a_vendor_without_features_that_lost_its_lock() {
    let setup = Setup::new("plugin-vendor-fetch-report");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[]);
    let dir = extras.join("tools/rusty");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"rusty\"\npermission = \"network\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"rusty\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let text = fs::read_to_string(extras.join("vendor.toml")).unwrap();
    fs::write(
        extras.join("vendor.toml"),
        text.replace("plugins = []", "plugins = [\"tools/rusty\"]"),
    )
    .unwrap();
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "a rust plugin"]);
    for args in [
        &[
            "trust",
            "add",
            "https://git.example.com/extras",
            "--plugins",
            "network",
        ][..],
        &["vendor", "lock"],
    ] {
        let output = lunar_json(&setup, args);
        assert!(output.status.success(), "{output:?}");
    }
    // The lock row edited to a lower permission than the plugin asks for.
    let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
    fs::write(
        setup.root.join("lunar.lock"),
        lock.replace("permission = \"network\"", "permission = \"sandbox\""),
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let fetched = json(&output);
    let report = &fetched["vendor_plugins"][0];
    assert_eq!(report["name"], "rusty", "{fetched}");
    assert_eq!(report["from"], "vendor:extras", "{fetched}");
    assert_eq!(report["error"]["code"], "plugin.not_locked", "{fetched}");
    assert_eq!(
        report["error"]["next"],
        serde_json::json!(["lunar vendor lock"])
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("warning["), "{stderr}");
}

#[test]
fn lock_tool_saves_while_a_vendor_without_features_is_not_locked() {
    let setup = Setup::new("plugin-vendor-lock-tool");
    vendor_repo(&setup, &[], "");
    plugin_vendor(&setup, "extras", &[("tools/extra", None)]);
    // The project's vendor graph is not checked: the vendor has no lock
    // row yet, as while a project moves to it.
    let output = lunar_json(&setup, &["lock", "--tool"]);
    if env!("LUNAR_TOOL_COMMIT").is_empty() || env!("LUNAR_TOOL_DIRTY") != "0" {
        // A test binary built from a modified tree cannot pin itself; it
        // still gets past the project's checks to say so.
        error(&output, "lock.tool_unpinnable", 4);
    } else {
        assert!(output.status.success(), "{output:?}");
        assert!(setup.root.join("lunar.lock").exists());
    }
    let output = lunar_json(&setup, &["plugin", "list"]);
    error(&output, "vendor.not_locked", 4);
}

#[test]
fn a_hook_plugin_of_a_vendor_that_no_vendor_requires_acts_on_nothing() {
    let setup = Setup::new("plugin-vendor-acts-on-nothing");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/extra", Some("sandbox"))]);
    let text = fs::read_to_string(extras.join("tools/extra/plugin.toml")).unwrap();
    fs::write(
        extras.join("tools/extra/plugin.toml"),
        text.replace("schema = 1", "hooks = [\"plan\"]\nschema = 1"),
    )
    .unwrap();
    git(&extras, &["commit", "-q", "-am", "a hook"]);
    for args in [
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"][..],
        &["vendor", "lock"],
    ] {
        let output = lunar_json(&setup, args);
        assert!(output.status.success(), "{output:?}");
    }
    for args in [&["plugin", "list"][..], &["plugin", "show", "extra"]] {
        let output = lunar_json(&setup, args);
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "plugin extra (vendor:extras) acts on no vendor: no loaded vendor requires extras"
            ),
            "{stderr}"
        );
    }
}

/// Serves the vendor without features `id` from a bare repository of its
/// own, `remotes/<id>` next to the project, in place of its clone: lunar.toml
/// names it, trusted up to `level`. Returns the bare repository, which is
/// empty until a test pushes to it.
fn remote_of(setup: &Setup, id: &str, level: &str) -> PathBuf {
    let bare = setup.base().join("remotes").join(id);
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    let text = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    let (from, to) = (
        format!("\"git@git.example.com:{id}\""),
        format!("\"git@git.example.com:remotes/{id}\""),
    );
    assert!(text.contains(&from), "{text}");
    fs::write(setup.root.join("lunar.toml"), text.replace(&from, &to)).unwrap();
    let url = format!("git@git.example.com:remotes/{id}");
    let output = lunar_json(setup, &["trust", "add", &url, "--plugins", level]);
    assert!(output.status.success(), "{output:?}");
    bare
}

/// Locks the lunar vendor alone, whose commit (the tip of its clone's
/// main, which the stand-in for ssh serves) is checked on the main branch
/// of its URL: one connection.
fn lock_lunar(setup: &Setup) {
    let calls = ssh_calls(setup);
    let output = lunar_json(setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(ssh_calls(setup), calls + 1);
}

/// How many times git started the stand-in for ssh: each a connection to a
/// remote.
fn ssh_calls(setup: &Setup) -> usize {
    fs::read_to_string(setup.base().join("ssh.log")).map_or(0, |log| log.lines().count())
}

fn lock_text(setup: &Setup) -> Option<String> {
    fs::read_to_string(setup.root.join("lunar.lock")).ok()
}

/// The message of a refused `vendor lock` for the plugin `name` at `commit`
/// that is not on the main branch of `url` (normalized).
fn off_main(output: &Output, name: &str, commit: &str, url: &str) -> String {
    let err = error(output, "trust.unconfirmed", 4);
    assert_eq!(err["at"], format!("lunar.lock: plugin {name}"), "{err}");
    let message = err["message"].as_str().unwrap().to_string();
    assert!(
        message.contains(&format!(
            "lunar.lock: plugin {name}: commit {commit} is not on the main branch of {url} (or could not be checked); its network or host plugins would run code that the trusted URL does not have"
        )),
        "{message}"
    );
    message
}

#[test]
fn a_network_or_host_plugin_is_locked_only_at_a_commit_on_the_main_branch_of_its_url() {
    const URL: &str = "git.example.com/remotes/extras";
    let setup = Setup::new("source-check");
    vendor_repo(&setup, &[], "");
    // The lunar vendor is locked first: its own commit is checked once,
    // and it stays as it is below.
    lock_lunar(&setup);
    let (extras, first) = plugin_vendor(&setup, "extras", &[("tools/bench", Some("host"))]);
    let remote = remote_of(&setup, "extras", "host");
    let remote_path = remote.to_str().unwrap();
    // Only the local clone has the commit: refused without a terminal, and
    // nothing is written.
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    off_main(&output, "bench", &first, URL);
    assert_eq!(lock_text(&setup), before);
    // Nor can a later command use the plugin.
    for args in [&["plugin", "fetch"][..], &["plugin", "run", "bench", "b1"]] {
        error(&lunar_json(&setup, args), "vendor.not_locked", 4);
    }
    // At the tip of the remote main: locked with a note, from one
    // connection (no fetch).
    git(&extras, &["push", "-q", remote_path, "main"]);
    let calls = ssh_calls(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plugin bench") && stderr.contains(&format!("on {URL} main")),
        "{stderr}"
    );
    assert_eq!(ssh_calls(&setup), calls + 1);
    // Rows that did not change reach no remote, which is now gone.
    let away = setup.base().join("remotes/away");
    fs::rename(&remote, &away).unwrap();
    let calls = ssh_calls(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // A project plugin that overrides it drops the row, which needs no
    // check either.
    setup.plugin("bench", None, PROBE);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!lock_text(&setup).unwrap().contains("bench"));
    assert_eq!(ssh_calls(&setup), calls);
    // Without the override the row comes back at the same commit and is
    // checked again; the remote cannot be reached (as offline), so it
    // needs a confirmation.
    fs::remove_dir_all(setup.plugins.join("bench")).unwrap();
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let message = off_main(&output, "bench", &first, URL);
    assert!(message.contains("(the check: "), "{message}");
    assert_eq!(lock_text(&setup), before);
    fs::rename(&away, &remote).unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // An ancestor of the remote main is fetched to tell: two connections.
    let manifest = extras.join("tools/bench/plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    for version in ["2", "3"] {
        fs::write(
            &manifest,
            text.replace("version = \"1\"", &format!("version = \"{version}\"")),
        )
        .unwrap();
        git(&extras, &["commit", "-q", "-am", version]);
        git(&extras, &["push", "-q", remote_path, "main"]);
    }
    git(&extras, &["reset", "-q", "--hard", "HEAD~1"]);
    let calls = ssh_calls(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!("on {URL} main")),
        "{output:?}"
    );
    assert_eq!(ssh_calls(&setup), calls + 2);
    let second = git(&extras, &["rev-parse", "HEAD"]);
    // Another url in lunar.toml at the same commit is checked again.
    let text = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        text.replace("remotes/extras\"", "remotes/moved\""),
    )
    .unwrap();
    let output = lunar_json(
        &setup,
        &[
            "trust",
            "add",
            "git@git.example.com:remotes/moved",
            "--plugins",
            "host",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    off_main(&output, "bench", &second, "git.example.com/remotes/moved");
    assert_eq!(lock_text(&setup), before);
    git(
        &setup.base().join("remotes"),
        &["clone", "-q", "--bare", remote_path, "moved"],
    );
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // A network plugin is checked like a host plugin.
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("permission = \"host\"", "permission = \"network\""),
    )
    .unwrap();
    git(&extras, &["commit", "-q", "-am", "network"]);
    let third = git(&extras, &["rev-parse", "HEAD"]);
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    off_main(&output, "bench", &third, "git.example.com/remotes/moved");
    assert_eq!(lock_text(&setup), before);
}

#[test]
fn one_commit_of_a_url_is_checked_once_for_all_of_its_plugins() {
    let setup = Setup::new("source-once");
    vendor_repo(&setup, &[], "");
    lock_lunar(&setup);
    let (extras, _) = plugin_vendor(
        &setup,
        "extras",
        &[
            ("tools/bench", Some("host")),
            ("tools/probe", Some("network")),
        ],
    );
    let remote = remote_of(&setup, "extras", "host");
    git(&extras, &["push", "-q", remote.to_str().unwrap(), "main"]);
    let calls = ssh_calls(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("on git.example.com/remotes/extras main")
            .count(),
        2,
        "{stderr}"
    );
    assert_eq!(ssh_calls(&setup), calls + 1);
}

#[test]
fn a_forged_history_or_a_rewritten_url_puts_no_commit_on_main() {
    const URL: &str = "git.example.com/remotes/extras";
    let setup = Setup::new("source-forged");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/bench", Some("host"))]);
    let remote = remote_of(&setup, "extras", "host");
    git(&extras, &["push", "-q", remote.to_str().unwrap(), "main"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let main = git(&extras, &["rev-parse", "HEAD"]);
    // A commit of the clone alone, which the clone's history then claims
    // is an ancestor of the remote main.
    let manifest = extras.join("tools/bench/plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("version = \"1\"", "version = \"2\""),
    )
    .unwrap();
    git(&extras, &["commit", "-q", "-am", "local"]);
    let local = git(&extras, &["rev-parse", "HEAD"]);
    let forged = |setup: &Setup| {
        // The forgery works for git in the clone.
        git(&extras, &["merge-base", "--is-ancestor", &local, &main]);
        let output = lunar_json(setup, &["vendor", "lock"]);
        off_main(&output, "bench", &local, URL);
    };
    git(&extras, &["replace", "--graft", &main, &local]);
    forged(&setup);
    git(&extras, &["replace", "-d", &main]);
    fs::create_dir_all(extras.join(".git/info")).unwrap();
    fs::write(extras.join(".git/info/grafts"), format!("{main} {local}\n")).unwrap();
    forged(&setup);
    fs::remove_file(extras.join(".git/info/grafts")).unwrap();
    // The url rewritten by the user's configuration, here only for lunar's
    // temporary repositories, to the clone itself (where the commit is
    // on main): the check would ask another repository, so it could not
    // be checked.
    fs::write(
        setup.base().join("rewrite"),
        "[url \"git@git.example.com:extras\"]\n\tinsteadOf = git@git.example.com:remotes/extras\n",
    )
    .unwrap();
    fs::write(
        setup.base().join("gitconfig"),
        format!(
            "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
            setup.home.join("tmp").display(),
            setup.base().join("rewrite").display()
        ),
    )
    .unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let message = off_main(&output, "bench", &local, URL);
    assert!(message.contains("(the check: "), "{message}");
    // Without the rewrite it is the commit that is not on main.
    fs::write(setup.base().join("gitconfig"), "").unwrap();
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let message = off_main(&output, "bench", &local, URL);
    assert!(!message.contains("(the check: "), "{message}");
}

#[test]
fn no_sandbox_puts_a_vendor_plugin_on_the_host_only_at_a_commit_on_main() {
    let setup = Setup::new("source-no-sandbox");
    vendor_repo(&setup, &[], "");
    lock_lunar(&setup);
    let (extras, commit) = plugin_vendor(&setup, "extras", &[("tools/probe", None)]);
    // The repository is trusted with host plugins, and its sandboxed
    // plugin needs no check to be locked.
    let remote = remote_of(&setup, "extras", "host");
    let calls = ssh_calls(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(ssh_calls(&setup), calls);
    let path = failing_bwrap("source-no-sandbox-fake");
    let fake_home = setup.base().join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    let args = [
        "--no-sandbox",
        "probe",
        "b1",
        "--",
        "/nonexistent/secret",
        "9",
        setup.home.to_str().unwrap(),
        setup.root.to_str().unwrap(),
        "/nonexistent",
        "on-host",
    ];
    // The locked commit is the clone's alone: refused, not asked.
    let output = setup.run(setup.lunar().env("PATH", &path), &args);
    let err = error(&output, "trust.unconfirmed", 4);
    assert_eq!(err["at"], "lunar.lock: plugin probe", "{err}");
    let message = err["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "plugin probe (from vendor:extras): commit {commit} is not on the main branch of git.example.com/remotes/extras (or could not be checked)"
        )),
        "{message}"
    );
    assert_eq!(runs(&setup, "probe"), 0);
    // On the remote main it runs on the host.
    git(&extras, &["push", "-q", remote.to_str().unwrap(), "main"]);
    let output = setup.run(
        setup.lunar().env("PATH", &path).env("HOME", &fake_home),
        &args,
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = json(&output);
    assert_eq!(document["run"]["from"], "vendor:extras");
    assert_eq!(document["run"]["isolation"], "host");
}

/// Sets `plugins` of the vendor.toml of `repo` to `paths`.
fn list_plugins(repo: &Path, paths: &[&str]) {
    let text = fs::read_to_string(repo.join("vendor.toml")).unwrap();
    let list: Vec<String> = paths.iter().map(|p| format!("\"{p}\"")).collect();
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            if line.starts_with("plugins = [") {
                format!("plugins = [{}]", list.join(", "))
            } else {
                line.to_string()
            }
        })
        .collect();
    fs::write(repo.join("vendor.toml"), lines.join("\n") + "\n").unwrap();
}

/// A Rust plugin at `path` of `repo` with `permission`, named after its
/// directory: a Cargo workspace of its own whose package takes its version
/// and edition from the workspace, as does a helper package that is a
/// member only as a path dependency. Its entry passes.
fn small_rust_plugin(repo: &Path, path: &str, permission: &str) {
    let dir = repo.join(path);
    let name = path.rsplit('/').next().unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("helper/src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"{name}\"\npermission = \"{permission}\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"{name}\"\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[package]\nname = \"{name}\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nhelper = {{ path = \"helper\" }}\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion.workspace = true\nedition.workspace = true\n",
    )
    .unwrap();
    fs::write(
        dir.join("helper/src/lib.rs"),
        "pub fn status() -> &'static str {\n    \"passed\"\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        format!(
            "fn main() {{\n    let out = std::env::var(\"LUNAR_PLUGIN_OUT\").unwrap();\n    let result = format!(\"{{{{\\\"schema_version\\\": 1, \\\"plugin\\\": \\\"{name}\\\", \\\"build_id\\\": \\\"b1\\\", \\\"status\\\": \\\"{{}}\\\"}}}}\", helper::status());\n    std::fs::write(format!(\"{{out}}/result.json\"), result).unwrap();\n}}\n"
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// The fetch report of the plugin `name`.
fn fetched<'a>(document: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    document["vendor_plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not in {document}"))
}

#[test]
fn a_vendor_without_features_fetches_on_the_host_only_with_an_effective_host_cargo_plugin() {
    if !bwrap_or_skip(
        "a_vendor_without_features_fetches_on_the_host_only_with_an_effective_host_cargo_plugin",
    ) {
        return;
    }
    let setup = Setup::new("plugin-vendor-host-fetch");
    let (repo, _) = vendor_repo(&setup, &[], "");
    // lunar's Rust plugins fetch by their own permission.
    small_rust_plugin(&repo, "tools/lrust", "sandbox");
    small_rust_plugin(&repo, "tools/lhost", "host");
    list_plugins(&repo, &["tools/lhost", "tools/lrust"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rust"]);
    let output = lunar_json(&setup, &["trust", "add", VENDOR_URL, "--plugins", "host"]);
    assert!(output.status.success(), "{output:?}");
    // A host plugin with an exec entry does not count.
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/tool", Some("host"))]);
    small_rust_plugin(&extras, "tools/rusty", "sandbox");
    small_rust_plugin(&extras, "tools/hostrust", "host");
    list_plugins(&extras, &["tools/hostrust", "tools/rusty", "tools/tool"]);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "rust"]);
    let output = lunar_json(
        &setup,
        &[
            "trust",
            "add",
            "git@git.example.com:extras",
            "--plugins",
            "host",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fetch = |setup: &Setup| {
        let output = lunar_json(setup, &["plugin", "fetch"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        json(&output)
    };
    // The vendor without features has a host Rust plugin: all of its Rust
    // plugins fetch on the host.
    let document = fetch(&setup);
    for (name, cargo) in [
        ("hostrust", "host"),
        ("rusty", "host"),
        ("lhost", "host"),
        ("lrust", "network"),
    ] {
        assert_eq!(
            fetched(&document, name)["cargo"],
            cargo,
            "{name}: {document}"
        );
    }
    // Overridden by a project plugin, it no longer counts: the network
    // sandbox, whatever its exec host plugin.
    setup.plugin("hostrust", None, PASSES);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = fetch(&setup);
    assert_eq!(
        fetched(&document, "rusty")["cargo"],
        "network",
        "{document}"
    );
    assert_eq!(fetched(&document, "lhost")["cargo"], "host", "{document}");
    assert_eq!(
        fetched(&document, "lrust")["cargo"],
        "network",
        "{document}"
    );
    assert!(
        !document["vendor_plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "hostrust"),
        "{document}"
    );
}

#[test]
fn a_vendor_without_features_builds_and_runs_its_rust_plugin_from_a_cold_home_beside_a_broken_one()
{
    if !bwrap_or_skip(
        "a_vendor_without_features_builds_and_runs_its_rust_plugin_from_a_cold_home_beside_a_broken_one",
    ) {
        return;
    }
    let setup = Setup::new("plugin-vendor-rust-cold");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/bad", None)]);
    // A plugin that cannot be extracted from the locked commit.
    // (A link inside the directory: some tar builds unpack a link that
    // leaves it as a plain file.)
    std::os::unix::fs::symlink("run.sh", extras.join("tools/bad/link")).unwrap();
    small_rust_plugin(&extras, "tools/rusty", "sandbox");
    list_plugins(&extras, &["tools/bad", "tools/rusty"]);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "rust"]);
    lock_command_vendor(&setup);
    // Cold: nothing fetched or built yet.
    assert!(!setup.home.join("plugin-cache").exists());
    let output = lunar_json(&setup, &["plugin", "fetch"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document = json(&output);
    let rusty = fetched(&document, "rusty");
    assert!(rusty["error"].is_null(), "{document}");
    assert_eq!(rusty["cargo"], "network", "{document}");
    assert_eq!(rusty["from"], "vendor:extras", "{document}");
    let bad = fetched(&document, "bad");
    assert_eq!(bad["error"]["code"], "plugin.not_extracted", "{document}");
    assert!(
        bad["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is a symbolic link in the vendor export"),
        "{document}"
    );
    // The sibling builds offline in the sandbox and runs there.
    let output = setup.run(&mut setup.lunar(), &["rusty", "b1"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("plugin rusty Cargo package rusty in the sandbox without network"),
        "{stderr}"
    );
    let document = json(&output);
    assert_eq!(document["run"]["isolation"], "sandbox", "{document}");
    assert_eq!(document["result"]["status"], "passed", "{document}");
    let output = lunar_json(&setup, &["plugin", "run", "bad", "b1"]);
    error(&output, "plugin.not_extracted", 4);
}

#[test]
fn a_vendor_whose_host_cargo_plugin_is_overridden_fetches_in_the_sandbox_and_reports_failures() {
    if !bwrap_or_skip(
        "a_vendor_whose_host_cargo_plugin_is_overridden_fetches_in_the_sandbox_and_reports_failures",
    ) {
        return;
    }
    let setup = Setup::new("plugin-vendor-sandbox-private");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[]);
    small_rust_plugin(&extras, "tools/hostrust", "host");
    // A Rust plugin with a git dependency that only the user's credentials
    // would reach; here no host reaches it.
    let dir = extras.join("tools/privy");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "name = \"privy\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"privy\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"privy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsecret = { git = \"https://git.invalid/private/secret\" }\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        dir.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"privy\"\nversion = \"0.1.0\"\ndependencies = [\n \"secret\",\n]\n\n[[package]]\nname = \"secret\"\nversion = \"0.1.0\"\nsource = \"git+https://git.invalid/private/secret#0123456789abcdef0123456789abcdef01234567\"\n",
    )
    .unwrap();
    list_plugins(&extras, &["tools/hostrust", "tools/privy"]);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "rust"]);
    let output = lunar_json(
        &setup,
        &[
            "trust",
            "add",
            "git@git.example.com:extras",
            "--plugins",
            "host",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    // Only the host Cargo plugin is overridden: the vendor's other Rust
    // plugin fetches in the network sandbox, and its failure is reported
    // as it is.
    setup.plugin("hostrust", None, PASSES);
    lock_command_vendor(&setup);
    let output = setup
        .lunar()
        .args(["--json", "-v", "plugin", "fetch"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document = json(&output);
    let privy = fetched(&document, "privy");
    assert!(privy["cargo"].is_null(), "{document}");
    assert!(
        privy["error"]["message"]
            .as_str()
            .unwrap()
            .contains("git.invalid/private/secret"),
        "{document}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "plugins: fetching the Cargo dependencies of plugin privy in the network sandbox"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("on the host"), "{stderr}");
}

#[test]
fn a_rust_plugin_reaching_out_of_its_directory_is_neither_locked_nor_found() {
    let setup = Setup::new("plugin-vendor-cargo-inputs");
    vendor_repo(&setup, &[], "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[]);
    small_rust_plugin(&extras, "tools/rusty", "sandbox");
    list_plugins(&extras, &["tools/rusty"]);
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "rust"]);
    // A package that is a member only as a path dependency and inherits:
    // locked.
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let good = lock_text(&setup).unwrap();
    let good_commit = git(&extras, &["rev-parse", "HEAD"]);
    // A committed top-level target, which the content key would leave out
    // and the build would see.
    fs::create_dir_all(extras.join("tools/rusty/target")).unwrap();
    fs::write(extras.join("tools/rusty/target/seen"), "x").unwrap();
    git(&extras, &["add", "-A"]);
    git(&extras, &["commit", "-q", "-m", "target"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "config.invalid", 4);
    assert_eq!(err["at"], "tools/rusty/target", "{err}");
    assert_eq!(lock_text(&setup).unwrap(), good);
    git(&extras, &["rm", "-q", "-r", "tools/rusty/target"]);
    git(&extras, &["commit", "-q", "-m", "no target"]);
    const PACKAGE: &str = "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let cases: [(&str, String, &str, &str); 8] = [
        (
            "a path dependency",
            format!("{PACKAGE}\n[dependencies]\nout = {{ path = \"../out\" }}\n\n[workspace]\n"),
            "Cargo.toml",
            "dependencies.out.path",
        ),
        (
            "an inherited workspace dependency",
            format!(
                "[workspace]\n\n[workspace.dependencies]\nout = {{ path = \"../out\" }}\n\n{PACKAGE}\n[dependencies]\nout = {{ workspace = true }}\n"
            ),
            "Cargo.toml",
            "workspace.dependencies.out.path",
        ),
        (
            "a replacement",
            format!("{PACKAGE}\n[replace]\n\"out:0.1.0\" = {{ path = \"../out\" }}\n\n[workspace]\n"),
            "Cargo.toml",
            "replace.\"out:0.1.0\".path",
        ),
        (
            "a workspace outside",
            "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nworkspace = \"..\"\n".to_string(),
            "Cargo.toml",
            "package.workspace",
        ),
        (
            "a build script outside",
            "[package]\nname = \"rusty\"\nversion = \"0.1.0\"\nbuild = \"../build.rs\"\n\n[workspace]\n"
                .to_string(),
            "Cargo.toml",
            "package.build",
        ),
        (
            "a library outside",
            format!("{PACKAGE}\n[lib]\npath = \"../lib.rs\"\n\n[workspace]\n"),
            "Cargo.toml",
            "lib.path",
        ),
        (
            "inheritance without a workspace inside",
            "[package]\nname = \"rusty\"\nversion.workspace = true\n".to_string(),
            "Cargo.toml",
            "package.version.workspace",
        ),
        (
            "inheritance from a workspace that does not have the package",
            format!(
                "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\n\n{PACKAGE}"
            ),
            "helper/Cargo.toml",
            "package.edition.workspace",
        ),
    ];
    for (case, manifest, file, key) in &cases {
        fs::write(extras.join("tools/rusty/Cargo.toml"), manifest).unwrap();
        git(&extras, &["commit", "-q", "-am", case]);
        let output = lunar_json(&setup, &["vendor", "lock"]);
        let err = error(&output, "config.invalid", 4);
        assert_eq!(
            err["at"],
            format!("tools/rusty/{file}: {key}"),
            "{case}: {err}"
        );
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("plugin rusty of vendor:extras at "),
            "{case}: {err}"
        );
        assert_eq!(lock_text(&setup).unwrap(), good, "{case}");
    }
    // A lock that records such a commit anyway: the plugin is not found.
    let bad_commit = git(&extras, &["rev-parse", "HEAD"]);
    fs::write(
        setup.root.join("lunar.lock"),
        good.replace(&good_commit, &bad_commit),
    )
    .unwrap();
    let output = lunar_json(&setup, &["plugin", "list"]);
    let err = error(&output, "config.invalid", 4);
    assert_eq!(
        err["at"], "tools/rusty/helper/Cargo.toml: package.edition.workspace",
        "{err}"
    );
}

/// Runs `lunar <args>` of `setup` in a terminal (script(1)) and answers
/// `answer`; `None` without script(1). Returns what the terminal showed.
fn in_terminal(setup: &Setup, args: &[&str], answer: &str) -> Option<String> {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipped: no script(1) for a terminal");
        return None;
    }
    let lunar = setup.lunar();
    let mut line = vec![lunar.get_program().to_string_lossy().into_owned()];
    line.extend(lunar.get_args().map(|a| a.to_string_lossy().into_owned()));
    line.extend(args.iter().map(|a| a.to_string()));
    let quoted: Vec<String> = line
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
        .collect();
    let mut child = Command::new("timeout")
        .args(["60", "script", "-qec", &quoted.join(" "), "/dev/null"])
        .envs(lunar.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env_remove("CI")
        .env_remove("LUNAR_WARN")
        .env_remove("LUNAR_ALLOW")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(answer.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The member `lunar-x` of the lunar vendor `repo`, requiring `requires`
/// besides `lunar`, committed.
fn member_requiring(repo: &Path, requires: &str) {
    fs::create_dir_all(repo.join("oems/x")).unwrap();
    fs::write(
        repo.join("oems/x/vendor.toml"),
        format!(
            "schema = 1\nid = \"lunar-x\"\nname = \"X\"\nnamespace = \"oems/x\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"{requires}]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        ),
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "member"]);
}

/// Gives the plugin `path` of the vendor without features `repo` a plan
/// hook, committed.
fn with_hook(repo: &Path, path: &str) {
    let file = repo.join(path).join("plugin.toml");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        text.replace("schema = 1", "hooks = [\"plan\"]\nschema = 1"),
    )
    .unwrap();
    git(repo, &["commit", "-q", "-am", "a hook"]);
}

#[test]
fn a_plugin_acting_on_more_vendors_of_another_repository_is_confirmed_in_a_terminal() {
    let setup = Setup::new("scope-confirm");
    let (repo, _) = vendor_repo(&setup, &[], "members = [\"oems/x\"]\n");
    member_requiring(&repo, "");
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/extra", Some("sandbox"))]);
    with_hook(&extras, "tools/extra");
    for args in [
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"][..],
        &["vendor", "lock"],
    ] {
        let output = lunar_json(&setup, args);
        assert!(output.status.success(), "{output:?}");
    }
    assert!(!lock_text(&setup).unwrap().contains("scope"));
    // lunar-x starts to require extras: its hook would act on lunar-x.
    member_requiring(&repo, ", { id = \"extras\", features = false }");
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugin extra: the plugin would now act on lunar-x"),
        "{err}"
    );
    assert_eq!(lock_text(&setup), before);
    // Confirmed in a terminal, the row records it.
    let Some(shown) = in_terminal(&setup, &["vendor", "lock"], "y\n") else {
        return;
    };
    assert!(shown.contains("now acts on lunar-x"), "{shown}");
    let lock = lock_text(&setup).unwrap();
    assert!(
        lock.contains("scope = [\n      \"lunar-x\",\n    ],"),
        "{shown}\n{lock}"
    );
    // The same plugin from another vendor without features, with the same
    // targets: what extras was granted does not pass to it.
    let (more, _) = plugin_vendor(&setup, "more", &[("tools/extra", Some("sandbox"))]);
    with_hook(&more, "tools/extra");
    plugin_vendor(&setup, "extras", &[]);
    member_requiring(
        &repo,
        ", { id = \"extras\", features = false }, { id = \"more\", features = false }",
    );
    let before = lock_text(&setup);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    let err = error(&output, "trust.unconfirmed", 4);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("plugin extra: the plugin would now act on lunar-x"),
        "{err}"
    );
    assert_eq!(lock_text(&setup), before);
    // Back in extras, and lunar-x no longer requires it: a note, no
    // question.
    fs::remove_dir_all(&more).unwrap();
    let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    let kept: Vec<&str> = lunar_toml
        .lines()
        .filter(|line| !line.contains("id = \"more\""))
        .collect();
    fs::write(setup.root.join("lunar.toml"), kept.join("\n") + "\n").unwrap();
    plugin_vendor(&setup, "extras", &[("tools/extra", Some("sandbox"))]);
    with_hook(&extras, "tools/extra");
    member_requiring(&repo, "");
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no longer acts on lunar-x"), "{stderr}");
    assert!(!lock_text(&setup).unwrap().contains("scope"));
}

#[test]
fn plugin_list_and_show_hold_a_plugin_to_the_scope_its_row_records() {
    let setup = Setup::new("scope-list");
    let (repo, _) = vendor_repo(&setup, &[], "members = [\"oems/x\"]\n");
    member_requiring(&repo, ", { id = \"extras\", features = false }");
    let (extras, _) = plugin_vendor(&setup, "extras", &[("tools/extra", Some("sandbox"))]);
    with_hook(&extras, "tools/extra");
    let output = lunar_json(
        &setup,
        &["trust", "add", VENDOR_URL, "--plugins", "sandbox"],
    );
    assert!(output.status.success(), "{output:?}");
    if in_terminal(&setup, &["vendor", "lock"], "y\n").is_none() {
        return;
    }
    let output = lunar_json(&setup, &["plugin", "show", "extra"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["lock_problem"], serde_json::Value::Null);
    // The row recorded without lunar-x (by hand): it may not run.
    let lock = lock_text(&setup).unwrap();
    let narrowed = lock.replace("    scope = [\n      \"lunar-x\",\n    ],\n", "");
    assert_ne!(narrowed, lock);
    fs::write(setup.root.join("lunar.lock"), narrowed).unwrap();
    let output = lunar_json(&setup, &["plugin", "show", "extra"]);
    assert!(output.status.success(), "{output:?}");
    let problem = json(&output)["lock_problem"].clone();
    assert!(
        problem.as_str().is_some_and(|p| p.contains(
            "plugin extra would act on vendor lunar-x, which lunar.lock does not record for it"
        )),
        "{problem}"
    );
    let output = lunar_json(&setup, &["plugin", "list"]);
    assert!(output.status.success(), "{output:?}");
    let list = json(&output);
    assert!(
        listed(&list, "extra")["lock_problem"]
            .as_str()
            .is_some_and(|p| p.contains("would act on vendor lunar-x")),
        "{list}"
    );
}

/// The vendor plugin `name` of `repo` at `plugins/<name>`: a copy of the
/// hook fixture (it answers each stage with `answers/<stage>.json`) with
/// `hooks`, the plugin.toml lines `extra` and the answers `plan` and
/// `configure`.
fn answering_plugin(
    dir: &Path,
    name: &str,
    hooks: &[&str],
    extra: &str,
    plan: &str,
    configure: &str,
) {
    let fixture = workspace().join("tests/fixtures/hook-plugins/hook-fixture");
    fs::create_dir_all(dir.join("answers")).unwrap();
    let hooks: Vec<String> = hooks.iter().map(|h| format!("\"{h}\"")).collect();
    fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nhooks = [{}]\npermission = \"sandbox\"\nschema = 1\nversion = \"1.0.0\"\n{extra}\n[entry]\nexec = [\"run.sh\"]\n",
            hooks.join(", ")
        ),
    )
    .unwrap();
    executable(
        &dir.join("run.sh"),
        &fs::read_to_string(fixture.join("run.sh")).unwrap(),
    );
    fs::write(dir.join("answers/plan.json"), plan).unwrap();
    fs::write(dir.join("answers/configure.json"), configure).unwrap();
}

/// A plan answer that selects `ids`.
fn selects(ids: &[&str]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| format!("\"{id}\"")).collect();
    format!(
        "{{\"schema_version\": 2, \"select\": [{}]}}",
        ids.join(", ")
    )
}

/// The configure answer that sets nothing.
const CONFIGURES_NOTHING: &str = r#"{"schema_version": 2, "options": {}, "record": {}}"#;

/// The feature `id` of `repo` that names plugin `plugin` (none: no
/// `plugin` line) on line 2 of its manifest.toml, with the options
/// `level` and `mark` (strings, default empty).
fn bound_feature(repo: &Path, id: &str, plugin: Option<&str>) {
    let dir = repo.join(id);
    fs::create_dir_all(&dir).unwrap();
    let named = plugin.map_or(String::new(), |p| format!("plugin = \"{p}\"\n"));
    fs::write(
        dir.join("manifest.toml"),
        format!(
            "name = \"{id}\"\n{named}license = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nbranches = [\"android14-6.1\"]\nmodes = [\"builtin\"]\n[preset]\nenable = true\n"
        ),
    )
    .unwrap();
    // The symbols are derived: LUNAR_<ID>, LUNAR_<ID>_LEVEL, LUNAR_<ID>_MARK.
    fs::write(
        dir.join("config.toml"),
        "[enable]\n\n[level]\ntype = \"string\"\ndefault = \"\"\n\n[mark]\ntype = \"string\"\ndefault = \"\"\n",
    )
    .unwrap();
    fs::write(dir.join("build.toml"), "").unwrap();
    fs::write(
        dir.join("README.md"),
        format!("# {id}\n\nA feature of the binding fixture.\n"),
    )
    .unwrap();
}

/// The project of `setup` with only the profiles and board files of the
/// binding tests: `fixture-plain` (the feature `plain`, which names no
/// plugin) and `fixture-board`, whose device layer names `tune` on line 4 of
/// `boards/device/fixture/device.toml`.
fn binding_project(setup: &Setup) {
    for dir in ["boards", "profiles"] {
        fs::remove_dir_all(setup.root.join(dir)).unwrap();
    }
    let files = [
        ("boards/soc/v/fixture.toml", ""),
        ("boards/oem/fixture/oem.toml", ""),
        ("boards/oem/fixture/os/os1.toml", ""),
        (
            "boards/device/fixture/device.toml",
            "soc = \"v/fixture\"\noem = \"fixture\"\n[kernel.\"android14-6.1\"]\nfeatures = [\"tune\"]\nstatus = \"planned\"\n",
        ),
        ("boards/device/fixture/stock/1.0.toml", "os = \"os1\"\n"),
        (
            "profiles/fixture-plain.toml",
            "name = \"fixture-plain\"\nsource = \"android14-6.1\"\nfeatures = [\"plain\"]\n",
        ),
        (
            "profiles/fixture-board.toml",
            "name = \"fixture-board\"\nsource = \"android14-6.1\"\ndevice = \"fixture\"\nstock = \"1.0\"\n",
        ),
    ];
    for (file, text) in files {
        let path = setup.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// A vendor whose feature `tune` names its plugin `drive` (plan and
/// configure hooks; the plan hook selects `tune`), locked, with the
/// project of [`binding_project`]. Returns the repository.
fn binding_vendor(setup: &Setup) -> PathBuf {
    let (repo, _) = vendor_repo(setup, &[], "");
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"plugins/drive\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    answering_plugin(
        &repo.join("plugins/drive"),
        "drive",
        &["plan", "configure"],
        "",
        &selects(&["tune"]),
        CONFIGURES_NOTHING,
    );
    bound_feature(&repo, "tune", Some("drive"));
    bound_feature(&repo, "plain", None);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "bound feature"]);
    binding_project(setup);
    lock_command_vendor(setup);
    repo
}

/// The problems of `report` (`check --all --json`) with code `code`, as
/// `(section, subject, file, line)`, sorted.
fn coded(report: &serde_json::Value, code: &str) -> Vec<(String, String, String, Option<u64>)> {
    let mut found = Vec::new();
    for section in report["sections"].as_array().unwrap() {
        for p in section["problems"].as_array().unwrap() {
            if p["code"] == code {
                found.push((
                    section["name"].as_str().unwrap().to_string(),
                    p["subject"].as_str().unwrap_or_default().to_string(),
                    p["file"].as_str().unwrap_or_default().to_string(),
                    p["line"].as_u64(),
                ));
            }
        }
    }
    found.sort();
    found
}

/// `tune/build.toml` with a `generated` entry, which its plugin `drive`
/// (no embed hook) cannot write: an `E-PLUGIN-REF` at the `plugin` line.
const GENERATED_BUILD: &str = "[flags]\ngenerated = [\"tune_table.h\"]\n";

#[test]
fn check_all_reports_a_wrong_binding_from_the_tree_each_section_reads() {
    if !bwrap_or_skip("check_all_reports_a_wrong_binding_from_the_tree_each_section_reads") {
        return;
    }
    let setup = Setup::new("binding-check-all");
    let repo = binding_vendor(&setup);
    let manifest = repo.join("tune/manifest.toml");
    let good = fs::read_to_string(&manifest).unwrap();
    let dir = format!("--vendor-dir={}", repo.display());
    let sections = [
        "check",
        "--all",
        "--offline",
        "--only",
        "vendor",
        "--only",
        "profiles",
    ];
    let check = |extra: &[&str]| {
        let output = lunar_json(&setup, &[&sections[..], extra].concat());
        assert_eq!(output.status.code(), Some(4), "{output:?}");
        json(&output)
    };
    let row = |section: &str, subject: &str, file: &str, line: u64| {
        (
            section.to_string(),
            subject.to_string(),
            file.to_string(),
            Some(line),
        )
    };
    // Whatever the binding, the board layer that names tune is the
    // profiles section's E-PLUGIN-DIRECT, at its own file and line.
    let direct = vec![row(
        "profiles",
        "fixture-board",
        "boards/device/fixture/device.toml",
        4,
    )];

    // The lock is right, the working tree wrong: the vendor section reads
    // the tree, the profiles section the locked commit.
    fs::write(repo.join("tune/build.toml"), GENERATED_BUILD).unwrap();
    let report = check(&[]);
    assert_eq!(
        coded(&report, "E-PLUGIN-REF"),
        [row("vendor", "tune", "tune/manifest.toml", 2)],
        "{report}"
    );
    assert_eq!(coded(&report, "E-PLUGIN-DIRECT"), direct, "{report}");
    // With --vendor-dir both read the tree.
    let report = check(&[&dir]);
    assert_eq!(
        coded(&report, "E-PLUGIN-REF"),
        [
            row("profiles", "fixture-plain", "tune/manifest.toml", 2),
            row("vendor", "tune", "tune/manifest.toml", 2),
        ],
        "{report}"
    );
    assert_eq!(coded(&report, "E-PLUGIN-DIRECT"), direct, "{report}");

    // The lock is wrong, the working tree right: the locked commit has the
    // generated entry and the plugin line one line lower.
    fs::write(&manifest, format!("# Driven by its plugin.\n{good}")).unwrap();
    git(&repo, &["commit", "-q", "-am", "generated"]);
    let wrong = git(&repo, &["rev-parse", "HEAD"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    if !output.status.success() {
        // `vendor lock` refuses the commit: lock it by hand.
        let lock = fs::read_to_string(setup.root.join("lunar.lock")).unwrap();
        let right = git(&repo, &["rev-parse", "HEAD~1"]);
        assert!(lock.contains(&right), "{lock}");
        fs::write(setup.root.join("lunar.lock"), lock.replace(&right, &wrong)).unwrap();
    }
    fs::write(&manifest, &good).unwrap();
    fs::write(repo.join("tune/build.toml"), "").unwrap();
    let report = check(&[]);
    assert_eq!(
        coded(&report, "E-PLUGIN-REF"),
        [row("profiles", "fixture-plain", "tune/manifest.toml", 3)],
        "{report}"
    );
    assert_eq!(coded(&report, "E-PLUGIN-DIRECT"), direct, "{report}");
    // With --vendor-dir both read the right tree.
    let report = check(&[&dir]);
    assert_eq!(coded(&report, "E-PLUGIN-REF"), [], "{report}");
    assert_eq!(coded(&report, "E-PLUGIN-DIRECT"), direct, "{report}");
}

/// The entry of `list` (an array of objects) whose `key` is `value`.
fn entry<'a>(list: &'a serde_json::Value, key: &str, value: &str) -> &'a serde_json::Value {
    list.as_array()
        .unwrap_or_else(|| panic!("{list}"))
        .iter()
        .find(|e| e[key] == value)
        .unwrap_or_else(|| panic!("no {key} {value} in {list}"))
}

/// The text output of `args`, which succeed.
fn lunar_text(setup: &Setup, args: &[&str]) -> String {
    let output = setup.lunar().args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The JSON output of `args`, which succeed.
fn lunar_value(setup: &Setup, args: &[&str]) -> serde_json::Value {
    let output = lunar_json(setup, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    json(&output)
}

#[test]
fn the_outputs_name_every_reason_and_the_plugin_that_acted() {
    if !bwrap_or_skip("the_outputs_name_every_reason_and_the_plugin_that_acted") {
        return;
    }
    let setup = Setup::new("binding-outputs");
    let repo = binding_vendor(&setup);
    // The project's plugins are in its directory `own`.
    let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    let start = lunar_toml.find("[plugins]\npaths = [").unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        format!("{}[plugins]\npaths = [\"own\"]\n", &lunar_toml[..start]),
    )
    .unwrap();
    // drive: two keys that select tune (one plain too), a plan hook that
    // selects tune and a configure hook that sets one of its options and
    // expects a module not to load. watch: names no feature and only
    // expects modules not to load, one of them the same.
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"plugins/drive\", \"plugins/watch\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    answering_plugin(
        &repo.join("plugins/drive"),
        "drive",
        &["plan", "configure"],
        "table = \"tune\"\n\n[keys.\"tune.a\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"tune\", \"plain\"]\nsince = \"1.0.0\"\n\n[keys.\"tune.b\"]\ntype = \"bool\"\ndescription = \"d\"\nselects = [\"tune\"]\nsince = \"1.0.0\"\n",
        &selects(&["tune"]),
        r#"{"schema_version": 2, "options": {"tune": {"level": "hook"}}, "expect": {"modules_not_loaded": [{"name": "both", "origin": "list:x"}]}}"#,
    );
    answering_plugin(
        &repo.join("plugins/watch"),
        "watch",
        &["configure"],
        "",
        &selects(&[]),
        r#"{"schema_version": 2, "expect": {"modules_not_loaded": [{"name": "solo", "origin": "list:y"}, {"name": "both", "origin": "list:y"}]}}"#,
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "keys and watch"]);
    let output = lunar_json(&setup, &["vendor", "lock"]);
    assert!(output.status.success(), "{output:?}");
    // A project plugin sets one option of plain, the profile the other.
    answering_plugin(
        &setup.root.join("own/tuner"),
        "tuner",
        &["configure"],
        "",
        &selects(&[]),
        r#"{"schema_version": 2, "options": {"plain": {"level": "hook"}}}"#,
    );
    fs::write(
        setup.root.join("profiles/fixture-keys.toml"),
        "name = \"fixture-keys\"\nsource = \"android14-6.1\"\n\n[features]\nplain = { config = { mark = \"layer\" } }\n\n[tune]\na = true\nb = true\n",
    )
    .unwrap();

    // Every reason, in the order layer > key > plugin.
    let key = |key: &str, line: u32| {
        serde_json::json!({
            "key": key,
            "plugin": "drive",
            "origins": [format!("profiles/fixture-keys.toml:{line}")],
        })
    };
    let hook = |file: &str| serde_json::json!({ "plugin": "drive", "file": file });
    let tune_reasons = serde_json::json!([
        key("tune.a", 8),
        key("tune.b", 9),
        hook("plugins/drive/plugin.toml")
    ]);
    let plain_reasons = serde_json::json!([
        { "layer": "profile", "file": "profiles/fixture-keys.toml" },
        key("tune.a", 8),
    ]);
    let shown = lunar_value(&setup, &["profile", "show", "--resolved", "fixture-keys"]);
    let tune = entry(&shown["features"], "id", "tune");
    assert_eq!(tune["selected_by"], tune_reasons, "{shown}");
    assert_eq!(tune["layer"], "key", "{shown}");
    assert_eq!(tune["file"], "profiles/fixture-keys.toml", "{shown}");
    assert_eq!(
        entry(&shown["features"], "id", "plain")["selected_by"],
        plain_reasons,
        "{shown}"
    );
    let plan = lunar_value(&setup, &["build", "fixture-keys", "--plan"]);
    assert_eq!(
        entry(&plan["features"], "id", "tune")["selected_by"],
        tune_reasons,
        "{plan}"
    );
    assert_eq!(
        entry(&plan["features"], "id", "plain")["selected_by"],
        plain_reasons,
        "{plan}"
    );

    // Each config line has the origin of its own value.
    let config = |line: &str| {
        let found = entry(&shown["config"], "line", line);
        (found["layer"].clone(), found["file"].clone())
    };
    assert_eq!(
        config("CONFIG_LUNAR_PLAIN_LEVEL=\"hook\""),
        ("plugin".into(), "own/tuner/plugin.toml".into()),
        "{shown}"
    );
    assert_eq!(
        config("CONFIG_LUNAR_PLAIN_MARK=\"layer\""),
        ("feature".into(), "plain/manifest.toml".into()),
        "{shown}"
    );
    assert_eq!(
        config("CONFIG_LUNAR_TUNE_LEVEL=\"hook\""),
        ("plugin".into(), "plugins/drive/plugin.toml".into()),
        "{shown}"
    );

    // A plugin that names no feature is the source of what it expects.
    assert_eq!(
        shown["modules_not_loaded_sources"],
        serde_json::json!({
            "both": ["list:x (plugin drive)", "list:y (plugin watch)"],
            "solo": ["list:y (plugin watch)"],
        }),
        "{shown}"
    );

    // explain: the plugin a feature names, and why a profile has it.
    let explained = lunar_value(&setup, &["explain", "tune"]);
    assert_eq!(
        explained["definition"]["plugin"],
        serde_json::json!({ "name": "drive", "vendor": "lunar" }),
        "{explained}"
    );
    let text = lunar_text(&setup, &["explain", "tune"]);
    assert!(
        text.lines()
            .any(|l| l.trim_start().starts_with("plugin:") && l.ends_with(" drive (vendor lunar)")),
        "{text}"
    );
    let text = lunar_text(&setup, &["explain", "tune", "--profile", "fixture-keys"]);
    assert!(text.contains("  key tune.a (plugin drive)  "), "{text}");
    let text = lunar_text(&setup, &["explain", "tune", "--profile", "fixture-plain"]);
    assert!(
        text.contains("  plugin drive  plugins/drive/plugin.toml\n"),
        "{text}"
    );

    // plugin show: the features that name the plugin.
    let drive = lunar_value(&setup, &["plugin", "show", "drive"]);
    assert_eq!(drive["features"], serde_json::json!(["tune"]), "{drive}");
    assert_eq!(drive["overrides"], serde_json::json!([]), "{drive}");
    let text = lunar_text(&setup, &["plugin", "show", "drive"]);
    assert!(text.contains("\nfeatures: tune\n"), "{text}");
    assert!(!text.contains("overrides:"), "{text}");
    let watch = lunar_value(&setup, &["plugin", "show", "watch"]);
    assert_eq!(watch["features"], serde_json::json!([]), "{watch}");

    // A project plugin overrides drive: plan, show and explain name it and
    // its plugin.toml in the project.
    answering_plugin(
        &setup.root.join("own/drive"),
        "drive",
        &["plan"],
        "",
        &selects(&["tune"]),
        CONFIGURES_NOTHING,
    );
    let own = serde_json::json!([hook("own/drive/plugin.toml")]);
    let shown = lunar_value(&setup, &["profile", "show", "--resolved", "fixture-plain"]);
    let tune = entry(&shown["features"], "id", "tune");
    assert_eq!(tune["selected_by"], own, "{shown}");
    assert_eq!(
        (&tune["layer"], &tune["file"]),
        (&"plugin".into(), &"own/drive/plugin.toml".into()),
        "{shown}"
    );
    let plan = lunar_value(&setup, &["build", "fixture-plain", "--plan"]);
    let tune = entry(&plan["features"], "id", "tune");
    assert_eq!(tune["selected_by"], own, "{plan}");
    assert_eq!(
        (&tune["layer"], &tune["file"]),
        (&"plugin".into(), &"own/drive/plugin.toml".into()),
        "{plan}"
    );
    let explained = lunar_value(&setup, &["explain", "tune", "--profile", "fixture-plain"]);
    let tune = entry(&explained["in_profile"]["features"], "id", "tune");
    assert_eq!(tune["selected_by"], own, "{explained}");
    assert_eq!(tune["file"], "own/drive/plugin.toml", "{explained}");
    let text = lunar_text(&setup, &["explain", "tune", "--profile", "fixture-plain"]);
    assert!(
        text.contains("  plugin drive  own/drive/plugin.toml\n"),
        "{text}"
    );
    let drive = lunar_value(&setup, &["plugin", "show", "drive"]);
    assert_eq!(drive["features"], serde_json::json!(["tune"]), "{drive}");
    assert_eq!(
        drive["overrides"],
        serde_json::json!([{ "vendor": "lunar", "path": "plugins/drive" }]),
        "{drive}"
    );
    let text = lunar_text(&setup, &["plugin", "show", "drive"]);
    assert!(text.contains("\nfeatures: tune\n"), "{text}");
    assert!(
        text.contains("\noverrides: plugin drive of vendor lunar (plugins/drive)\n"),
        "{text}"
    );
}

/// A repository with features `acme` next to the project, in lunar.toml
/// and trusted to put code into the kernel build: its root vendor
/// requires lunar's and has the feature `acme/drv/x`.
fn acme_repo(setup: &Setup) -> (PathBuf, String) {
    let repo = setup.root.parent().unwrap().join("acme");
    let url = "git@git.example.com:acme";
    fs::create_dir_all(repo.join("acme/drv/x")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let lunar_toml = fs::read_to_string(setup.root.join("lunar.toml")).unwrap();
    fs::write(
        setup.root.join("lunar.toml"),
        lunar_toml.replacen(
            "vendor = [\n",
            &format!("vendor = [\n  {{ id = \"acme\", local = \"../acme\", url = \"{url}\" }},\n"),
            1,
        ),
    )
    .unwrap();
    let output = lunar_json(setup, &["trust", "add", url, "--features"]);
    assert!(output.status.success(), "{output:?}");
    fs::write(
        repo.join("vendor.toml"),
        "schema = 1\nid = \"acme\"\nname = \"Acme\"\nnamespace = \"acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
    )
    .unwrap();
    let feature = repo.join("acme/drv/x");
    fs::write(
        feature.join("manifest.toml"),
        "name = \"x\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n",
    )
    .unwrap();
    fs::write(
        feature.join("config.toml"),
        "[enable]\ndescription = \"A fixture.\"\n",
    )
    .unwrap();
    fs::write(feature.join("build.toml"), "").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "acme"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    (repo, commit)
}

#[test]
fn the_vendor_source_of_a_command_is_the_repository_that_vendor_selects() {
    let setup = Setup::new("command-vendor-acme");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        r#"["vendor"]"#,
        "#!/bin/sh\nset -eu\ncat > input.json\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":%s,\"text\":\"ok\"}' \"$(cat input.json)\" >result.json\n",
    );
    let (acme, acme_commit) = acme_repo(&setup);
    lock_command_vendor(&setup);
    if !bwrap_or_skip("the_vendor_source_of_a_command_is_the_repository_that_vendor_selects") {
        return;
    }
    // acme requires lunar: its index resolves with lunar's locked commit,
    // and the command gets acme's tree and acme's features alone.
    let output = lunar_json(&setup, &["publish", "--vendor", "acme"]);
    assert!(output.status.success(), "{output:?}");
    let context = json(&output);
    assert_eq!(context["vendor_index"]["vendor"], "acme", "{context}");
    let features: Vec<&str> = context["vendor_index"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(features, ["acme/drv/x"], "{context}");
    let source = &context["sources"]["vendor"];
    assert_eq!(source["id"], "acme", "{context}");
    assert_eq!(source["commit"], acme_commit.as_str(), "{context}");
    // A working tree of acme, named by ID.
    let dir = format!("--vendor-dir=acme={}", acme.display());
    let output = lunar_json(&setup, &["publish", &dir]);
    assert!(output.status.success(), "{output:?}");
    let context = json(&output);
    assert_eq!(context["sources"]["vendor"]["dirty"], true, "{context}");
    assert_eq!(context["vendor_index"]["vendor"], "acme", "{context}");
    // lunar's stays the default; a --vendor-dir of another repository than
    // --vendor is refused.
    let output = lunar_json(&setup, &["publish"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["vendor_index"]["vendor"], "lunar");
    let output = lunar_json(&setup, &["publish", "--vendor", "lunar", &dir]);
    error(&output, "vendor.directory_invalid", 4);
}

// Global plugins through the real CLI. `lunar vendor add --global` asks
// on a terminal and reads the official index, so the tests write what it
// leaves directly: a bare repository with the tag and global.toml.

const GLOBAL_URL: &str = "https://github.com/acme/lunar-tools";

/// The global vendor `acme-tools` of `setup`, as `lunar vendor add
/// --global` leaves it below `<base>/data` (XDG_DATA_HOME): its command
/// plugins `(name, commands)`, each of which says `<name> ran`, at the
/// tag `v1` of its bare repository, and a row of global.toml for each.
fn global_vendor(setup: &Setup, plugins: &[(&str, &[&str])]) {
    global_vendor_with(setup, plugins, &[]);
}

/// [`global_vendor`] with the Rust plugins `rust` too, each a Cargo
/// package without dependencies and with the command of its name.
fn global_vendor_with(setup: &Setup, plugins: &[(&str, &[&str])], rust: &[&str]) {
    let base = setup.base();
    let work = base.join("global-work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let quoted = |items: Vec<String>| {
        items
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let paths = plugins
        .iter()
        .map(|(name, _)| format!("p/{name}"))
        .chain(rust.iter().map(|name| format!("p/{name}")))
        .collect();
    fs::write(
        work.join("vendor.toml"),
        format!(
            "schema = 1\nid = \"acme-tools\"\nname = \"Acme tools\"\nvisibility = \"public\"\nplugins = [{}]\n\n[license]\nspdx = \"Apache-2.0\"\n",
            quoted(paths)
        ),
    )
    .unwrap();
    for (name, commands) in plugins {
        let dir = work.join("p").join(name);
        fs::create_dir_all(&dir).unwrap();
        let commands = quoted(commands.iter().map(|c| c.to_string()).collect());
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\nversion = \"1\"\npermission = \"sandbox\"\ncommands = [{commands}]\n\n[entry]\nexec = [\"run.sh\"]\n"
            ),
        )
        .unwrap();
        executable(
            &dir.join("run.sh"),
            &format!(
                "#!/bin/sh\nprintf '{{\"schema_version\":2,\"exit\":0,\"document\":{{\"by\":\"{name}\"}},\"text\":\"{name} ran\"}}' >\"$LUNAR_PLUGIN_OUT/result.json\"\n"
            ),
        );
    }
    for name in rust {
        let dir = work.join("p").join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("plugin.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\nversion = \"1\"\npermission = \"sandbox\"\ncommands = [\"{name}\"]\n\n[entry]\ncargo = \"{name}\"\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.lock"),
            format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "v1"]);
    git(&work, &["tag", "v1"]);
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let data = base.join("data/lunar");
    let bare = data
        .join("vendors")
        .join(lunar_core::global::repository_name(GLOBAL_URL).unwrap());
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "--template="]);
    let source = work.to_str().unwrap();
    git(
        &bare,
        &["fetch", "-q", source, "+refs/tags/v1:refs/tags/v1"],
    );
    let mut text = format!(
        "schema = 1\n\n[[vendor]]\nid = \"acme-tools\"\nurl = \"{GLOBAL_URL}\"\ntag = \"v1\"\ncommit = \"{commit}\"\n"
    );
    let rows = plugins
        .iter()
        .map(|(name, commands)| (*name, commands.iter().map(|c| c.to_string()).collect()))
        .chain(rust.iter().map(|name| (*name, vec![name.to_string()])));
    for (name, commands) in rows {
        let commands = quoted(commands);
        text.push_str(&format!(
            "\n[[plugin]]\nname = \"{name}\"\nfrom = \"global:acme-tools\"\npath = \"p/{name}\"\ncommit = \"{commit}\"\npermission = \"sandbox\"\ncommands = [{commands}]\nreads = []\n"
        ));
    }
    fs::write(data.join("global.toml"), text).unwrap();
    fs::write(data.join("global.toml.lock"), "").unwrap();
}

/// lunar for the global plugins of `setup`: its data and cache below
/// `<base>`, in the project, or outside one (`outside`) in `<base>/outside`
/// with a LUNAR_HOME of its own.
fn global_lunar(setup: &Setup, outside: bool) -> Command {
    let base = setup.base();
    let mut command = if outside {
        let dir = base.join("outside");
        fs::create_dir_all(&dir).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lunar"));
        command
            .current_dir(dir)
            .arg("--home")
            .arg(base.join("outside-home"))
            .env_remove("LUNAR_HOME")
            .env_remove("CI")
            .env_remove("LUNAR_WARN")
            .env_remove("LUNAR_ALLOW")
            .env_remove("LUNAR_DELEGATED")
            .env("GIT_CONFIG_GLOBAL", base.join("gitconfig"));
        command
    } else {
        setup.lunar()
    };
    command
        .env("XDG_DATA_HOME", base.join("data"))
        .env("XDG_CACHE_HOME", base.join("cache"));
    command
}

#[test]
fn outside_a_project_a_global_command_runs_and_is_listed() {
    if !bwrap_or_skip("outside_a_project_a_global_command_runs_and_is_listed") {
        return;
    }
    let setup = Setup::new("global-outside");
    global_vendor(&setup, &[("zapper", &["zapper"])]);
    let output = global_lunar(&setup, true)
        .args(["--json", "zapper"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["by"], "zapper");
    let output = global_lunar(&setup, true).arg("zapper").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"zapper ran\n");
    let output = global_lunar(&setup, true)
        .args(["--json", "plugin", "list"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let list = json(&output);
    assert_eq!(list["plugins"], serde_json::json!([]), "{list}");
    assert_eq!(list["global"]["unavailable"], serde_json::Value::Null);
    let zapper = listed(&list["global"], "zapper");
    assert_eq!(zapper["from"], "global:acme-tools");
    assert_eq!(zapper["available"], true);
    assert_eq!(zapper["commands"], serde_json::json!(["zapper"]));
}

#[test]
fn in_a_project_its_command_plugin_wins_over_a_global_one() {
    if !bwrap_or_skip("in_a_project_its_command_plugin_wins_over_a_global_one") {
        return;
    }
    let setup = Setup::new("global-shadowed-command");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        "[]",
        "#!/bin/sh\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":{\"by\":\"exporter\"},\"text\":\"exporter ran\"}' >\"$LUNAR_PLUGIN_OUT/result.json\"\n",
    );
    lock_command_vendor(&setup);
    global_vendor(&setup, &[("gpub", &["publish"]), ("zapper", &["zapper"])]);
    let output = global_lunar(&setup, false)
        .args(["--json", "publish"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["by"], "exporter");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "command publish runs plugin exporter (vendor:lunar); plugin gpub of global:acme-tools provides it too"
        ),
        "{stderr}"
    );
    // A global plugin runs where the project has no provider.
    let output = global_lunar(&setup, false)
        .args(["--json", "zapper"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["by"], "zapper");
}

#[test]
fn a_bad_global_toml_is_a_warning_and_project_commands_still_run() {
    if !bwrap_or_skip("a_bad_global_toml_is_a_warning_and_project_commands_still_run") {
        return;
    }
    let setup = Setup::new("global-bad-toml");
    let (repo, _) = vendor_repo(&setup, &[("tools/exporter", None)], "");
    write_command(
        &repo,
        "tools/exporter",
        "[]",
        "#!/bin/sh\nprintf '{\"schema_version\":2,\"exit\":0,\"document\":{\"by\":\"exporter\"},\"text\":\"exporter ran\"}' >\"$LUNAR_PLUGIN_OUT/result.json\"\n",
    );
    lock_command_vendor(&setup);
    global_vendor(&setup, &[("zapper", &["zapper"])]);
    let file = setup.base().join("data/lunar/global.toml");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("schema = 1", "schema = 1\nextra = 1")).unwrap();
    let warned = |output: &Output| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("the global plugins are not used"),
            "{stderr}"
        );
    };
    let output = global_lunar(&setup, false)
        .args(["--json", "publish"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["by"], "exporter");
    warned(&output);
    // A command that nothing provides keeps the project's own error.
    let output = global_lunar(&setup, false)
        .args(["--json", "zapper"])
        .output()
        .unwrap();
    error(&output, "cli.command_unknown", 4);
    warned(&output);
}

/// `lunar plugin fetch --global` fetches the global Rust plugins outside a
/// project, and in a project without loading it: lunar.toml that does not
/// read and a lock that pins another lunar do not stop it. `plugin fetch`
/// without `--global` loads the project and stops there.
#[test]
fn plugin_fetch_global_runs_outside_a_project_and_never_loads_one() {
    if !bwrap_or_skip("plugin_fetch_global_runs_outside_a_project_and_never_loads_one") {
        return;
    }
    let setup = Setup::new("global-fetch");
    global_vendor_with(&setup, &[("zapper", &["zapper"])], &["kbuilt"]);
    let fetched = |output: &Output| {
        assert!(output.status.success(), "{output:?}");
        let document = json(output);
        let all = document["global_plugins"].as_array().unwrap().clone();
        assert_eq!(all.len(), 1, "{document}");
        assert_eq!(all[0]["name"], "kbuilt", "{document}");
        assert_eq!(all[0]["from"], "global:acme-tools", "{document}");
        assert_eq!(all[0]["cargo"], "network", "{document}");
        assert_eq!(all[0]["error"], serde_json::Value::Null, "{document}");
    };
    let output = global_lunar(&setup, true)
        .args(["--json", "plugin", "fetch", "--global"])
        .output()
        .unwrap();
    fetched(&output);
    // A project that cannot be loaded.
    let root = setup.root.clone();
    fs::write(root.join("lunar.toml"), "this is not [toml\n").unwrap();
    let other = "0".repeat(40);
    fs::write(
        root.join("lunar.lock"),
        format!("version = 4\n[lunar]\nversion = \"0.0.9\"\ncommit = \"{other}\"\n"),
    )
    .unwrap();
    let output = global_lunar(&setup, false)
        .args(["--json", "plugin", "fetch", "--global"])
        .output()
        .unwrap();
    fetched(&output);
    let output = global_lunar(&setup, false)
        .args(["--json", "plugin", "fetch"])
        .output()
        .unwrap();
    let error = error(&output, "config.invalid", 4);
    assert_eq!(error["at"], "lunar.toml:1", "{error}");
}
