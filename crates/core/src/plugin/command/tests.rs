use super::*;
use crate::config::lock::{LockedGroup, LockedTool};
use crate::config::module_groups::BuiltBy;
use anyhow::anyhow;
use serde_json::json;
use std::os::unix::fs::{PermissionsExt, chown, symlink};
use std::process::Command as Process;

pub(super) fn scratch(test: &str) -> v2::RunDir {
    let home =
        Home::new(std::env::temp_dir().join(format!("lunar-command-test-{}", std::process::id())));
    v2::RunDir::new(&home, "test", test).unwrap()
}

pub(super) fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn command_results_obey_the_closed_outcome_table() {
    for exit in [0, 1, 2, 3, 4, 5] {
        for document in [serde_json::Value::Null, json!({"answer": 1})] {
            for text in [None, Some("answer")] {
                for error in [
                    serde_json::Value::Null,
                    json!({"code": "demo.bad_thing", "message": "no"}),
                ] {
                    let answer = json!({"schema_version": 2, "exit": exit, "document": document, "text": text, "error": error});
                    let report = !document.is_null() && text.is_some() && error.is_null();
                    let failure = document.is_null() && text.is_none() && !error.is_null();
                    let accepted = match exit {
                        0 | 3 => report,
                        1 => failure,
                        4 => report || failure,
                        _ => false,
                    };
                    assert_eq!(
                        parse_result(&serde_json::to_vec(&answer).unwrap()).is_ok(),
                        accepted,
                        "{answer}"
                    );
                }
            }
        }
    }
    for answer in [
        json!({"schema_version": 1, "exit": 0, "document": {}, "text": ""}),
        json!({"schema_version": 2, "exit": 0, "document": [], "text": ""}),
        json!({"schema_version": 2, "exit": 0, "document": {}, "text": "", "extra": 0}),
        json!({"schema_version": 2, "exit": 1, "error": {"code": "Demo.error", "message": "bad"}}),
        json!({"schema_version": 2, "exit": 4, "error": {"code": "demo.error", "message": "bad", "next": ["a".repeat(ERROR_TEXT_LIMIT + 1)]}}),
        json!({"schema_version": 2, "exit": 4, "error": {"code": "demo.error", "message": "bad", "extra": "bad"}}),
    ] {
        assert!(parse_result(&serde_json::to_vec(&answer).unwrap()).is_err());
    }
    let result = parse_result(br#"{"schema_version":2,"exit":4,"error":{"code":"demo.refused","message":"message","at":"line","why":"reason","hint":"fix it","next":["lunar demo"]}}"#).unwrap();
    let error = reported_error(result.error.unwrap(), result.exit);
    let report = crate::infra::error::error_report(&error);
    assert_eq!(report.code, "demo.refused");
    assert_eq!(report.exit_code, 4);
    assert_eq!(report.at.as_deref(), Some("line"));
    assert_eq!(report.why.as_deref(), Some("reason"));
    assert_eq!(report.hint.as_deref(), Some("fix it"));
    assert_eq!(report.next, ["lunar demo"]);
}

#[test]
fn vendor_index_uses_original_visibility_and_requirements() {
    let run = scratch("index");
    let dir = &run.path;
    write(
        dir,
        "vendor.toml",
        "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nbranches = [\"*\"]\nvisibility = \"public\"\nmembers = [\"oems/member\"]\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    write(
        dir,
        "oems/member/vendor.toml",
        "schema = 1\nid = \"lunar-member\"\nname = \"Member\"\nnamespace = \"oems/member\"\nrequires = [\"lunar\"]\nbranches = [\"*\"]\nvisibility = \"private\"\n[license]\nspdx = \"GPL-2.0-only\"\n",
    );
    let feature = "name = \"Feature\"\naliases = [\"alias\"]\n[license]\nspdx = \"GPL-2.0-only\"\n[origin]\nkind = \"original\"\n[support]\nbranches = [\"*\"]\nmodes = [\"builtin\"]\n";
    write(dir, "core/derived/manifest.toml", feature);
    write(
        dir,
        "core/derived/main.rs",
        "// SPDX-License-Identifier: GPL-2.0\n",
    );
    write(
        dir,
        "core/written/manifest.toml",
        &format!(
            "{feature}\n[relations]\nrequires = [\"other/two\", \"other/one\", \"other/two\"]\n"
        ),
    );
    write(dir, "oems/member/core/private/manifest.toml", feature);
    write(
        dir,
        "oems/member/core/modules/group.toml",
        "name = \"Group\"\n",
    );
    write(dir, "core/subsystem.toml", "title = \"Core\"\n");
    write(dir, "core/broken/manifest.toml", "visibility = \"wrong\"\n");
    let group = |name: &str, vendor: &str| LockedGroup {
        id: name.to_string(),
        branch: "android14-6.1".to_string(),
        builder: BuiltBy::Lunar,
        commit: "a".repeat(40),
        from: format!("vendor:{vendor}"),
        path: "group".to_string(),
    };
    let lock = Lock {
        groups: vec![
            group("groups/other/two", "other"),
            group("groups/other/one", "other"),
            group("groups/other/two", "other"),
            group("core/ours", "lunar"),
        ],
        ..Lock::default()
    };
    let part = Tree::Dir(dir.to_path_buf()).part(&run.parent).unwrap();
    let mut original = VendorIndex::compose(vec![part]).unwrap().unwrap();
    // The Rust runtime that the index holds, which names the derived
    // requirement; declaring it in the tree would make the index wait for a
    // scan of the sources.
    original.runtime = Some(crate::build::rust_runtime::lunar());
    let index = vendor_index(&original, &lock).unwrap();
    assert_eq!(index.schema_version, 1);
    assert_eq!(index.vendor, "lunar");
    assert_eq!(
        index
            .vendors
            .iter()
            .map(|vendor| (
                vendor.id.as_str(),
                vendor.dir.as_str(),
                vendor.visibility.as_deref()
            ))
            .collect::<Vec<_>>(),
        [
            ("lunar", "", Some("public")),
            ("lunar-member", "oems/member", Some("private")),
        ]
    );
    let derived = index
        .features
        .iter()
        .find(|feature| feature.id == "core/derived")
        .unwrap();
    assert_eq!(derived.requires, ["rust/lunar"]);
    assert!(derived.requires_written.is_empty());
    assert_eq!(derived.aliases, ["alias"]);
    assert_eq!(derived.visibility.as_deref(), Some("public"));
    let written = index
        .features
        .iter()
        .find(|feature| feature.id == "core/written")
        .unwrap();
    assert_eq!(written.requires, ["other/one", "other/two"]);
    assert_eq!(written.requires_written, written.requires);
    let private = index
        .features
        .iter()
        .find(|feature| feature.id == "oems/member/core/private")
        .unwrap();
    assert_eq!(private.visibility.as_deref(), Some("private"));
    assert_eq!(index.groups[0].visibility.as_deref(), Some("private"));
    assert_eq!(index.subsystems, ["core"]);
    assert_eq!(index.allow_scopes.len(), CHECKS.len());
    assert!(index.allow_scopes.values().any(|scope| scope == "path"));
    assert!(index.allow_scopes.values().any(|scope| scope == "feature"));
    assert_eq!(index.other_groups, ["groups/other/one", "groups/other/two"]);
    assert!(
        index
            .problems
            .iter()
            .any(|problem| problem.contains("core/broken/manifest.toml"))
    );
}

#[test]
fn tool_local_reads_the_pinned_commit_and_lunar_dir_is_independent() {
    let run = scratch("tool-local");
    let mut project =
        Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"))
            .unwrap();
    project.root = run.path.clone();
    let repo = run.path.join("build");
    fs::create_dir(&repo).unwrap();
    let git = |args| git::run_in(&run.parent, &repo, args).unwrap();
    git(&["init"]);
    write(&repo, "input", "locked");
    git(&["add", "input"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-m",
        "first",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    write(&repo, "input", "dirty");
    let lock = Lock {
        lunar: Some(LockedTool {
            version: "0.1.0".to_string(),
            commit: commit.clone(),
            url: None,
        }),
        ..Lock::default()
    };
    let plugin = super::super::discover::parse(&run.path.join("demo"), "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"demo\"]\nreads = [\"lunar\"]\n[entry]\nexec = [\"run.sh\"]\n".to_string(), super::super::Origin::Vendor { id: "lunar".to_string(), owner: "lunar".to_string(), url: "https://example.invalid/owner/repo".to_string(), path: "demo".to_string(), commit: commit.clone() }).unwrap();
    let home = Home::new(run.path.join("home"));
    let trust = trust::Trust::default();
    let side = |project, lock, lunar_dir| ProjectSide {
        project,
        lock,
        trust: &trust,
        vendor: VendorInput::locked(),
        vendor_id: crate::config::LUNAR_VENDOR.to_string(),
        lunar_dir,
        plugins: PluginsSource::Unavailable("no vendor without features"),
    };
    let request = Request {
        plugin: &plugin,
        home: &home,
        lunar_exe: Path::new("lunar"),
        command: Command::default(),
        out: None,
        requires: Vec::new(),
        bwrap: None,
        project: None,
    };
    let unconfigured = project.clone();
    assert!(local_lunar(&side(&unconfigured, &lock, None), &run.parent).is_err());
    project.config.tool = toml::from_str("local = \"build\"").unwrap();
    let target = run.path.join("locked");
    let (context, _) = sources(
        &request,
        &side(&project, &lock, None),
        &run.parent,
        &target,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(context.lunar.unwrap().commit, Some(commit));
    assert_eq!(
        fs::read_to_string(target.join("lunar/input")).unwrap(),
        "locked"
    );
    let unpinned = Lock::default();
    let target = run.path.join("working");
    let (context, _) = sources(
        &request,
        &side(&unconfigured, &unpinned, Some(&repo)),
        &run.parent,
        &target,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(context.lunar.unwrap().dirty);
    assert_eq!(
        fs::read_to_string(target.join("lunar/input")).unwrap(),
        "dirty"
    );
}

#[test]
fn the_context_carries_the_command_input_only_when_given() {
    let scratch = scratch("command-input");
    let project =
        Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"))
            .unwrap();
    let origin = super::super::Origin::Vendor {
        id: "lunar".to_string(),
        owner: "lunar".to_string(),
        url: "https://example.invalid/owner/repo".to_string(),
        path: "demo".to_string(),
        commit: "a".repeat(40),
    };
    let plugin = super::super::discover::parse(
        &scratch.path.join("demo"),
        "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"demo\"]\n[entry]\nexec = [\"run.sh\"]\n\n[mcp.demo]\ndescription = \"Demo.\"\n".to_string(),
        origin,
    )
    .unwrap();
    let home = Home::new(scratch.path.join("home"));
    let lock = Lock::default();
    let trust = trust::Trust::default();
    let input = json!({"id": "core/info", "limit": 3});
    for given in [Some(input.clone()), None] {
        let request = Request {
            plugin: &plugin,
            home: &home,
            lunar_exe: Path::new("lunar"),
            command: Command {
                name: "demo".to_string(),
                args: vec!["first".to_string()],
                json: true,
                input: given
                    .as_ref()
                    .map(|value| value.as_object().unwrap().clone()),
            },
            out: None,
            requires: Vec::new(),
            bwrap: None,
            project: Some(ProjectSide {
                project: &project,
                lock: &lock,
                trust: &trust,
                vendor: VendorInput::locked(),
                vendor_id: crate::config::LUNAR_VENDOR.to_string(),
                lunar_dir: None,
                plugins: PluginsSource::Unavailable("no vendor without features"),
            }),
        };
        let written =
            serde_json::to_value(context(&request, CommandSources::default(), None)).unwrap();
        assert_eq!(written["stage"], "command");
        assert_eq!(written["command"]["args"], json!(["first"]));
        match &given {
            Some(input) => assert_eq!(written["command"]["input"], *input),
            None => assert!(written["command"].get("input").is_none(), "{written}"),
        }
        let read: CommandContext = serde_json::from_value(written).unwrap();
        assert_eq!(read.command, request.command);
    }
}

#[test]
fn a_selected_provider_over_its_repository_cap_cannot_prepare_sources() {
    // The provider of the lunar vendor, and of a vendor without features:
    // each is capped by its own repository's entry, whatever the other's.
    for (id, url, other) in [
        (
            "lunar",
            "example.invalid/owner/repo",
            "example.invalid/owner/extras",
        ),
        (
            "extras",
            "example.invalid/owner/extras",
            "example.invalid/owner/repo",
        ),
    ] {
        let scratch = scratch(&format!("command-trust-{id}"));
        let home = Home::new(scratch.path.join("home"));
        let project = Project::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"),
        )
        .unwrap();
        let lock = Lock::default();
        let trust = trust::Trust::parse(&format!(
            "schema = 1\ntrusted = [{{ url = \"{url}\", plugins = \"none\" }}, {{ url = \"{other}\", plugins = \"sandbox\" }}]\n"
        ))
        .unwrap();
        let origin = super::super::Origin::Vendor {
            id: id.to_string(),
            owner: id.to_string(),
            url: format!("https://{url}"),
            path: "demo".to_string(),
            commit: "a".repeat(40),
        };
        let plugin = super::super::discover::parse(
            &scratch.path.join("demo"),
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"demo\"]\nreads = [\"lunar\"]\n[entry]\nexec = [\"run.sh\"]\n".to_string(),
            origin,
        )
        .unwrap();
        let error = run(Request {
            plugin: &plugin,
            home: &home,
            lunar_exe: Path::new("lunar"),
            command: Command::default(),
            out: None,
            requires: Vec::new(),
            bwrap: None,
            project: Some(ProjectSide {
                project: &project,
                lock: &lock,
                trust: &trust,
                vendor: VendorInput::locked(),
                vendor_id: crate::config::LUNAR_VENDOR.to_string(),
                lunar_dir: Some(&scratch.path.join("nonexistent")),
                plugins: PluginsSource::Unavailable("no vendor without features"),
            }),
        })
        .unwrap_err();
        assert_eq!(error_report(&error).code, "trust.unconfirmed", "{id}");
        assert!(format!("{error:#}").contains(url), "{id}: {error:#}");
        assert!(!scratch.path.join("home").exists());
    }
}

#[test]
fn install_replaces_an_empty_dir_and_applies_the_umask() {
    const CHILD: &str = "LUNAR_TEST_COMMAND_UMASK";
    if std::env::var_os(CHILD).is_none() {
        let output = Process::new("sh")
            .args(["-c", "umask 027; exec \"$@\"", "test"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "plugin::command::tests::install_replaces_an_empty_dir_and_applies_the_umask",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    let run = scratch("install-mode");
    write(&run.path, "out/regular", "data");
    write(&run.path, "out/exec", "data");
    fs::create_dir(run.path.join("out/empty")).unwrap();
    fs::set_permissions(
        run.path.join("out/exec"),
        fs::Permissions::from_mode(0o4711),
    )
    .unwrap();
    fs::create_dir(run.parent.join("parent")).unwrap();
    symlink("parent", run.parent.join("alias")).unwrap();
    let dest = run.parent.join("alias/dest");
    fs::create_dir(&dest).unwrap();
    install::Destination::check(&dest)
        .unwrap()
        .install(&run.fd, &alone)
        .unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&dest), 0o750);
    assert_eq!(mode(&dest.join("empty")), 0o750);
    assert_eq!(mode(&dest.join("regular")), 0o640);
    assert_eq!(mode(&dest.join("exec")), 0o750);
    assert_eq!(fs::read_to_string(dest.join("exec")).unwrap(), "data");
    let siblings: Vec<_> = fs::read_dir(dest.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(siblings, ["dest"]);
}

fn assert_unsafe_output(path: &Path, directory: &Path, why: &str) {
    let Err(error) = install::Destination::check(path) else {
        panic!("accepted unsafe output path {}", path.display());
    };
    let report = crate::infra::error::error_report(&error);
    assert_eq!(report.code, "command.out_invalid");
    assert_eq!(report.exit_code, 4);
    let message = error.to_string();
    assert!(message.contains(&directory.display().to_string()));
    assert!(message.contains(why), "{message}");
}

#[test]
fn preflight_refuses_group_writable_nonsticky_directories() {
    let run = scratch("install-unsafe-mode");
    let directory = run.parent.join("unsafe");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o775)).unwrap();
    let why = "writable by other users and not sticky";
    assert_unsafe_output(&directory.join("missing/dest"), &directory, why);
    assert_unsafe_output(&directory, &directory, why);
}

#[test]
fn preflight_refuses_a_directory_owned_by_another_non_root_user() {
    let run = scratch("install-unsafe-owner");
    let parent = run.parent.join("foreign");
    fs::create_dir(&parent).unwrap();
    let owner = if super::super::tree::euid() == 65534 {
        65533
    } else {
        65534
    };
    if chown(&parent, Some(owner), None).is_err() {
        eprintln!("skipping foreign owner test: cannot change directory ownership");
        return;
    }
    assert_unsafe_output(
        &parent.join("dest"),
        &parent,
        &format!("owned by user {owner}"),
    );
}

#[test]
fn preflight_accepts_the_root_owned_sticky_tmp_directory() {
    let run = scratch("install-sticky-parent");
    let dest = Path::new("/tmp").join(run.parent.file_name().unwrap());
    install::Destination::check(&dest).unwrap();
}

#[test]
fn install_rejects_links_special_files_and_last_minute_destination_changes() {
    let run = scratch("install-reject");
    write(&run.path, "out/file", "data");
    let dest = run.parent.join("dest");
    let assert_gone = || {
        assert!(fs::read_dir(&run.parent).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".lunar-")
        }))
    };
    let code = |error: anyhow::Error| crate::infra::error::error_report(&error).code;
    let fifo = run.path.join("out/fifo");
    assert!(
        Process::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let destination = install::Destination::check(&dest).unwrap();
    assert_eq!(
        code(destination.install(&run.fd, &alone).unwrap_err()),
        "command.output_invalid"
    );
    assert_gone();
    fs::remove_file(fifo).unwrap();
    let link = run.path.join("out/link");
    symlink("file", &link).unwrap();
    let destination = install::Destination::check(&dest).unwrap();
    assert_eq!(
        code(destination.install(&run.fd, &alone).unwrap_err()),
        "command.output_invalid"
    );
    assert_gone();
    fs::remove_file(link).unwrap();
    let destination = install::Destination::check(&dest).unwrap();
    write(&dest, "existing", "keep");
    assert_eq!(
        code(destination.install(&run.fd, &alone).unwrap_err()),
        "command.out_invalid"
    );
    assert_eq!(fs::read_to_string(dest.join("existing")).unwrap(), "keep");
    assert_gone();
    let source = run.path.join("out");
    fs::rename(&source, run.path.join("moved")).unwrap();
    symlink("moved", &source).unwrap();
    let new_dest = dest.with_file_name("new");
    let destination = install::Destination::check(&new_dest).unwrap();
    assert_eq!(
        code(destination.install(&run.fd, &alone).unwrap_err()),
        "command.output_invalid"
    );
    assert!(!new_dest.exists());
}

#[test]
fn install_creates_missing_parents_below_the_pinned_ancestor() {
    let run = scratch("install-pinned-ancestor");
    write(&run.path, "out/file", "verified");
    let ancestor = run.parent.join("ancestor");
    let pinned = run.parent.join("pinned");
    fs::create_dir(&ancestor).unwrap();
    let out = ancestor.join("missing/nested/dest");
    let destination = install::Destination::check(&out).unwrap();
    assert!(!ancestor.join("missing").exists());
    fs::rename(&ancestor, &pinned).unwrap();
    fs::create_dir(&ancestor).unwrap();
    destination.install(&run.fd, &alone).unwrap();
    assert!(!ancestor.join("missing").exists());
    assert_eq!(
        fs::read_to_string(pinned.join("missing/nested/dest/file")).unwrap(),
        "verified"
    );
}

#[test]
fn parallel_installs_share_a_missing_parent() {
    let run = scratch("install-shared-parent");
    write(&run.path, "out/file", "verified");
    let parent = run.parent.join("missing/nested");
    let first = parent.join("first");
    let second = parent.join("second");
    let first_destination = install::Destination::check(&first).unwrap();
    let second_destination = install::Destination::check(&second).unwrap();
    assert!(!parent.exists());
    let source = &run.fd;
    std::thread::scope(|scope| {
        let first_install = scope.spawn(move || first_destination.install(source, &alone));
        second_destination.install(source, &alone).unwrap();
        first_install.join().unwrap().unwrap();
    });
    for dest in [first, second] {
        assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "verified");
    }
    assert_eq!(
        fs::metadata(parent).unwrap().permissions().mode() & 0o022,
        0
    );
}

#[test]
fn install_refuses_links_and_unsafe_directories_created_after_preflight() {
    let run = scratch("install-late-parent");
    write(&run.path, "out/file", "verified");
    let parent = run.parent.join("missing");
    let dest = parent.join("dest");
    let target = run.parent.join("target");
    fs::create_dir(&target).unwrap();
    let dest_with_link = install::Destination::check(&dest).unwrap();
    let dest_with_unsafe_dir = install::Destination::check(&dest).unwrap();
    symlink(&target, &parent).unwrap();
    let error = dest_with_link.install(&run.fd, &alone).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&error).code,
        "command.output_invalid"
    );
    assert!(!target.join("dest").exists());
    fs::remove_file(&parent).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o775)).unwrap();
    let error = dest_with_unsafe_dir.install(&run.fd, &alone).unwrap_err();
    assert!(format!("{error:#}").contains("writable by other users and not sticky"));
    assert!(fs::read_dir(&parent).unwrap().next().is_none());
}

#[test]
fn install_accepts_a_long_valid_destination_name() {
    let run = scratch("install-long-name");
    write(&run.path, "out/file", "verified");
    let dest = run.parent.join("x".repeat(255));
    fs::create_dir(&dest).unwrap();
    install::Destination::check(&dest)
        .unwrap()
        .install(&run.fd, &alone)
        .unwrap();
    assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "verified");
}

#[test]
fn installation_verifies_a_vendor_tree_by_its_root_file() {
    let run = scratch("install-verify");
    let source = run.path.join("out");
    let dest = run.parent.join("dest");
    let install = || {
        install::Destination::check(&dest)
            .unwrap()
            .install(&run.fd, &alone)
    };
    write(&source, "vendor.toml", "schema = 99");
    let error = install().unwrap_err();
    assert!(format!("{error:#}").contains("vendor tree does not index"));
    assert!(!dest.exists());
}

#[test]
fn installation_verifies_a_tree_without_features_by_its_plugins() {
    let run = scratch("install-verify-plugins");
    let source = run.path.join("out");
    let dest = run.parent.join("dest");
    let install = || {
        install::Destination::check(&dest)
            .unwrap()
            .install(&run.fd, &alone)
    };
    let vendor = |plugins: &str| {
        format!(
            "schema = 1\nid = \"extras\"\nname = \"E\"\nvisibility = \"public\"\nplugins = [{plugins}]\nlicense = {{ spdx = \"Apache-2.0\" }}\n"
        )
    };
    let plugin = "schema = 1\nname = \"demo\"\nversion = \"1\"\n[entry]\nexec = [\"run.sh\"]\n";
    // A listed plugin without plugin.toml.
    write(&source, "vendor.toml", &vendor("\"tools/demo\""));
    let error = install().unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot read tools/demo/plugin.toml"),
        "{error:#}"
    );
    assert!(!dest.exists());
    // An exec entry that is not an executable file.
    write(&source, "tools/demo/plugin.toml", plugin);
    write(&source, "tools/demo/run.sh", "#!/bin/sh\n");
    let error = install().unwrap_err();
    assert!(
        format!("{error:#}").contains("the exec entry must be an executable regular file"),
        "{error:#}"
    );
    assert!(!dest.exists());
    // One name listed twice.
    fs::set_permissions(
        source.join("tools/demo/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    write(&source, "other/demo/plugin.toml", plugin);
    write(&source, "other/demo/run.sh", "#!/bin/sh\n");
    fs::set_permissions(
        source.join("other/demo/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    write(
        &source,
        "vendor.toml",
        &vendor("\"tools/demo\", \"other/demo\""),
    );
    let error = install().unwrap_err();
    assert!(
        format!("{error:#}").contains("plugin demo is declared more than once"),
        "{error:#}"
    );
    assert!(!dest.exists());
    // A valid tree is installed.
    write(&source, "vendor.toml", &vendor("\"tools/demo\""));
    install().unwrap();
    assert!(dest.join("tools/demo/plugin.toml").is_file());
}

/// The sandbox of a command plugin binds the sources that lunar staged
/// below its run's private parent, and refuses before the entry starts a
/// source or a plugin directory that is, holds or lies in a protected tree
/// of LUNAR_HOME: the build keys, the build trees, or another run's
/// directory in the scratch directory, also when only `..` names it.
#[test]
fn a_command_sandbox_binds_its_staged_sources_and_no_protected_tree() {
    let Some(bwrap) =
        super::super::hook::testing::bwrap("a_command_sandbox_binds_its_staged_sources")
    else {
        return;
    };
    let root = std::env::temp_dir().join(format!("lunar-command-reach-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let home = Home::new(root.join("home"));
    let manifest = "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"demo\"]\nreads = [\"vendor\"]\n[entry]\nexec = [\"run.sh\"]\n";
    let plugin_at = |dir: &Path| {
        write(dir, "plugin.toml", manifest);
        write(
            dir,
            "run.sh",
            "#!/bin/sh\nset -e\ncat /lunar/src/vendor/marker >/dev/null\necho '{}' >/lunar/run/result.json\n",
        );
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let origin = super::super::Origin::Vendor {
            id: "lunar".to_string(),
            owner: "lunar".to_string(),
            url: "https://example.invalid/owner/repo".to_string(),
            path: "demo".to_string(),
            commit: "a".repeat(40),
        };
        super::super::discover::parse(dir, manifest.to_string(), origin).unwrap()
    };
    let staged_in = |run: &v2::RunDir| {
        let source = run.parent.join("src/vendor");
        write(&source, "marker", "staged");
        source
    };
    let execute = |plugin: &Plugin, run: &v2::RunDir, source: &Path| {
        let entry = super::super::ResolvedEntry {
            program: plugin.dir.join("run.sh"),
            args: Vec::new(),
        };
        v2::Execution {
            home: &home,
            plugin,
            bwrap: &bwrap,
            entry: &entry,
            run,
            context: b"{}",
            inputs: &[],
            sources: &[(source.to_path_buf(), Path::new(SOURCE_DIR).join("vendor"))],
            timeout: 60,
            result_limit: RESULT_LIMIT,
        }
        .execute(|bytes| Ok(bytes.to_vec()), |why| anyhow!("{why}"))
    };
    let refused = |result: Result<Vec<u8>>, what: &str| {
        let error = match result {
            Ok(_) => panic!("the sandbox started with {what}"),
            Err(error) => error,
        };
        assert_eq!(
            error_report(&error).code,
            "plugin.sandbox_unsafe",
            "{error:#}"
        );
        assert!(format!("{error:#}").contains(what), "{error:#}");
    };
    let plugin = plugin_at(&root.join("demo"));

    // Its own staged source: the entry reads it.
    let run = v2::RunDir::new(&home, "command", "demo").unwrap();
    let staged = staged_in(&run);
    if let Err(error) = execute(&plugin, &run, &staged) {
        panic!("{error:#}");
    }

    // A source in the build keys or the build trees.
    for (tree, what) in [
        (crate::build::pipeline::KEYS_DIR, "the build keys"),
        (crate::infra::home::WORK_DIR, "the build trees"),
    ] {
        let source = home.root().join(tree).join("vendor");
        write(&source, "marker", "protected");
        let run = v2::RunDir::new(&home, "command", "demo").unwrap();
        refused(execute(&plugin, &run, &source), what);
    }

    // Another run's staged source, by its own path and through `..` below
    // this run's parent.
    let other = v2::RunDir::new(&home, "command", "other").unwrap();
    let theirs = staged_in(&other);
    let run = v2::RunDir::new(&home, "command", "demo").unwrap();
    refused(execute(&plugin, &run, &theirs), "the scratch directory");
    staged_in(&run);
    let name = other.parent.file_name().unwrap();
    let dotted = run
        .parent
        .join("src/..")
        .join("..")
        .join(name)
        .join("src/vendor");
    refused(execute(&plugin, &run, &dotted), "the scratch directory");

    // A plugin directory in the build trees, with its own staged source.
    let inside = plugin_at(&home.root().join(crate::infra::home::WORK_DIR).join("demo"));
    let run = v2::RunDir::new(&home, "command", "demo").unwrap();
    let staged = staged_in(&run);
    refused(execute(&inside, &run, &staged), "the build trees");
    drop((run, other));
    let _ = fs::remove_dir_all(&root);
}

/// A working tree that `--vendor-dir`, `--lunar-dir` or `--plugins-dir`
/// names is copied into the sources only when it neither is, holds nor
/// lies in a protected tree of LUNAR_HOME (a project whose LUNAR_HOME is
/// its own `.lunar`, for one): nothing of it is copied otherwise.
#[test]
fn a_working_tree_that_holds_lunar_home_is_not_copied_into_the_sources() {
    let root = std::env::temp_dir().join(format!("lunar-command-tree-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let project = root.join("project");
    write(&project, "vendor.toml", "schema = 1\n");
    let home = Home::new(project.join(".lunar"));
    write(home.root(), "keys/lunar/signing_key.pem", "secret");
    let reach = super::super::sandbox::Reach::new(&home, "plugin demo");
    let tmp = root.join("tmp");
    let staged = root.join("src");
    fs::create_dir_all(&tmp).unwrap();
    fs::create_dir_all(&staged).unwrap();
    for tree in [project.clone(), home.root().join("keys")] {
        let mut bindings = Vec::new();
        let error = layout(
            &Tree::Dir(tree.clone()),
            "vendor",
            &tmp,
            &staged,
            &mut bindings,
            &reach,
        )
        .err()
        .unwrap_or_else(|| panic!("{} was copied", tree.display()));
        assert_eq!(
            error_report(&error).code,
            "plugin.sandbox_unsafe",
            "{error:#}"
        );
        assert!(bindings.is_empty());
        assert!(!staged.join("vendor").exists(), "{}", tree.display());
    }
    // A tree beside LUNAR_HOME is copied.
    let beside = root.join("vendor");
    write(&beside, "vendor.toml", "schema = 1\n");
    let mut bindings = Vec::new();
    layout(
        &Tree::Dir(beside),
        "vendor",
        &tmp,
        &staged,
        &mut bindings,
        &reach,
    )
    .unwrap();
    assert_eq!(bindings.len(), 1);
    let _ = fs::remove_dir_all(&root);
}

/// The index check of an exported tree of one repository read alone.
fn alone(dir: &Path) -> Result<()> {
    VendorIndex::from_dir(dir).map(|_| ())
}
