// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::*;

const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";
const B: &str = "1111111111111111111111111111111111111111";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunar-global-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn document() -> Document {
    Document {
        schema: 1,
        vendor: vec![GlobalVendor {
            id: "acme-tools".to_string(),
            url: "https://github.com/acme/lunar-tools".to_string(),
            tag: "v1.2.0".to_string(),
            commit: A.to_string(),
        }],
        plugin: vec![GlobalPlugin {
            name: "kfmt".to_string(),
            from: "global:acme-tools".to_string(),
            path: "plugins/kfmt".to_string(),
            commit: A.to_string(),
            permission: Permission::Sandbox,
            commands: vec!["kfmt".to_string()],
            reads: vec!["vendor".to_string()],
        }],
    }
}

#[test]
fn global_toml_round_trips_with_one_field_per_line() {
    let text = document().render().unwrap();
    assert!(
        text.starts_with("# Written by `lunar vendor add --global`; do not edit.\n"),
        "{text}"
    );
    assert!(text.contains("vendor = [\n  {\n"), "{text}");
    assert!(text.contains("\n    id = \"acme-tools\",\n"), "{text}");
    assert!(!text.contains("[[plugin]]"), "{text}");
    assert_eq!(Document::parse(&text).unwrap(), document());
}

#[test]
fn rows_that_lunar_does_not_write_are_refused() {
    let text = document().render().unwrap();
    let refused = |edit: &dyn Fn(&mut Document)| {
        let mut document = document();
        edit(&mut document);
        let text = toml::to_string(&document).unwrap();
        assert!(Document::parse(&text).is_err(), "{text}");
    };
    assert!(Document::parse(&text.replace("schema = 1", "schema = 2")).is_err());
    assert!(Document::parse(&text.replace("reads = [", "extra = 1\n    reads = [")).is_err());
    refused(&|d| d.vendor[0].id = "Acme".to_string());
    refused(&|d| d.vendor[0].url = "http://github.com/acme/lunar-tools".to_string());
    refused(&|d| d.vendor[0].url = "git@github.com:acme/lunar-tools.git".to_string());
    refused(&|d| d.vendor[0].tag = "-x..y".to_string());
    refused(&|d| d.vendor[0].commit = "abc".to_string());
    refused(&|d| {
        let mut other = d.vendor[0].clone();
        other.id = "other".to_string();
        other.url = "https://github.com/acme/lunar-tools.git".to_string();
        d.vendor.push(other);
    });
    refused(&|d| d.plugin[0].from = "global:other".to_string());
    refused(&|d| d.plugin[0].from = "vendor:acme-tools".to_string());
    refused(&|d| d.plugin[0].commit = B.to_string());
    refused(&|d| d.plugin[0].path = "plugins/other".to_string());
    refused(&|d| d.plugin[0].path = "../kfmt".to_string());
    refused(&|d| d.plugin[0].permission = Permission::Network);
    refused(&|d| d.plugin[0].commands.clear());
    refused(&|d| d.plugin[0].commands = vec!["build".to_string()]);
    refused(&|d| d.plugin[0].commands = vec!["kfmt".to_string(), "kfmt".to_string()]);
    refused(&|d| d.plugin[0].reads = vec!["home".to_string()]);
    refused(&|d| {
        let mut other = d.plugin[0].clone();
        other.name = "kfmt2".to_string();
        other.path = "plugins/kfmt2".to_string();
        d.plugin.push(other);
    });
    refused(&|d| {
        let mut other = d.plugin[0].clone();
        other.commands = vec!["other".to_string()];
        d.plugin.push(other);
    });
}

#[test]
fn only_plugins_that_only_provide_commands_are_usable() {
    let text = "schema = 1\nname = \"kfmt\"\nversion = \"1\"\ncommands = [\"kfmt\"]\n[entry]\nexec = [\"run.sh\"]\n";
    let manifest: Manifest = toml::from_str(text).unwrap();
    assert_eq!(usable(&manifest), None);
    // A program found next to lunar or on PATH is not in the approved
    // commit.
    let mut bin = manifest.clone();
    bin.entry.exec = None;
    bin.entry.bin = Some("kfmt".to_string());
    assert!(usable(&bin).unwrap().contains("its entry is bin"));
    let mut hooked = manifest.clone();
    hooked.hooks = vec![lunar_plugin_api::Stage::Plan];
    assert!(usable(&hooked).unwrap().contains("build hooks"));
    let mut keyed = manifest.clone();
    keyed.table = Some("kfmt".to_string());
    assert!(usable(&keyed).unwrap().contains("profile keys"));
    let mut data = manifest.clone();
    data.data = vec!["kfmt".to_string()];
    assert!(usable(&data).unwrap().contains("data directories"));
    let mut none = manifest.clone();
    none.commands.clear();
    assert!(usable(&none).unwrap().contains("no command"));
    let row = approval_row(&manifest, "acme-tools", "plugins/kfmt", A);
    assert_eq!(row.from, "global:acme-tools");
    assert_eq!(row.approved().commit, "");
    assert_eq!(
        row.approved(),
        approval_row(&manifest, "acme-tools", "plugins/kfmt", B).approved()
    );
}

#[test]
fn the_store_writes_and_reads_global_toml() {
    let root = scratch("store");
    let dir = root.join("data/lunar");
    assert!(Store::shared_in(dir.clone(), None).unwrap().is_none());
    let store = Store::exclusive_in(dir.clone(), None).unwrap();
    assert_eq!(store.read().unwrap(), Document::new());
    store.save(&document()).unwrap();
    drop(store);
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let store = Store::shared_in(dir.clone(), None).unwrap().unwrap();
    assert_eq!(store.read().unwrap(), document());
    let mut bad = document();
    bad.plugin[0].permission = Permission::Host;
    assert!(store.save(&bad).is_err());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_store_is_refused_inside_the_project_or_writable_by_others() {
    let root = scratch("refused");
    let project = root.join("project");
    fs::create_dir_all(&project).unwrap();
    let inside = project.join("data/lunar");
    let err = Store::exclusive_in(inside.clone(), Some(&project))
        .err()
        .unwrap();
    assert!(
        format!("{err:#}").contains("is inside the project"),
        "{err:#}"
    );
    assert!(Store::shared_in(inside, Some(&project)).is_err());

    let dir = root.join("data/lunar");
    drop(Store::exclusive_in(dir.clone(), None).unwrap());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
    let err = Store::shared_in(dir.clone(), None).err().unwrap();
    assert!(format!("{err:#}").contains("may write it"), "{err:#}");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    fs::write(dir.join(FILE), "schema = 1\n").unwrap();
    fs::set_permissions(dir.join(FILE), fs::Permissions::from_mode(0o664)).unwrap();
    let store = Store::shared_in(dir.clone(), None).unwrap().unwrap();
    assert!(store.read().is_err());
    drop(store);
    fs::remove_file(dir.join(FILE)).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere.toml"), dir.join(FILE)).unwrap();
    fs::write(root.join("elsewhere.toml"), "schema = 1\n").unwrap();
    let store = Store::shared_in(dir.clone(), None).unwrap().unwrap();
    let err = store.read().err().unwrap();
    assert!(
        format!("{err:#}").contains("does not follow a link"),
        "{err:#}"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_bare_repository_is_checked_before_it_is_read() {
    let root = scratch("bare");
    let tmp = root.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let repo = root.join("vendors/x.git");
    assert!(!bare_repository(&tmp, &repo).unwrap());
    fs::create_dir_all(&repo).unwrap();
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
    // An empty directory inside a work tree is not read as that work tree.
    let outer = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&root)
        .status()
        .unwrap();
    assert!(outer.success());
    // Git refuses it: what git said is shown, and nothing tells the user to
    // remove what may be a repository that a git setting refuses.
    let err = bare_repository(&tmp, &repo).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("not a git repository"), "{text}");
    assert!(text.contains("safe.bareRepository"), "{text}");
    assert!(!text.contains("remove it"), "{text}");
    fs::remove_dir_all(&repo).unwrap();
    let made = std::process::Command::new("git")
        .args(["init", "-q", "--bare", "--template="])
        .arg(&repo)
        .status()
        .unwrap();
    assert!(made.success());
    fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(bare_repository(&tmp, &repo).unwrap());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_global_toml_larger_than_lunar_reads_is_never_written() {
    let root = scratch("limit");
    let dir = root.join("data/lunar");
    let store = Store::exclusive_in(dir.clone(), None).unwrap();
    store.save(&Document::new()).unwrap();
    let before = fs::read(dir.join(FILE)).unwrap();
    let size = document().render().unwrap().len() as u64;
    assert!(document().writable_within(size).is_ok());
    let err = document().writable_within(size - 1).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "config.invalid", "{err:#}");
    assert!(
        format!("{err:#}").contains("nothing was written"),
        "{err:#}"
    );
    assert!(store.save_within(&document(), size - 1).is_err());
    assert_eq!(fs::read(dir.join(FILE)).unwrap(), before);
    store.save_within(&document(), size).unwrap();
    assert_eq!(store.read().unwrap(), document());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_global_toml_that_is_not_utf8_is_invalid() {
    let root = scratch("utf8");
    let dir = root.join("data/lunar");
    let store = Store::exclusive_in(dir.clone(), None).unwrap();
    fs::write(dir.join(FILE), b"schema = 1\n# \xff\n").unwrap();
    fs::set_permissions(dir.join(FILE), fs::Permissions::from_mode(0o600)).unwrap();
    let err = store.read().unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "config.invalid", "{err:#}");
    assert!(format!("{err:#}").contains("UTF-8"), "{err:#}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_link_at_vendors_is_refused() {
    let root = scratch("vendors-link");
    let dir = root.join("data/lunar");
    let store = Store::exclusive_in(dir.clone(), None).unwrap();
    let url = "https://github.com/acme/lunar-tools";
    // Reading makes nothing; writing makes `vendors`.
    let repo = store.repository_path(url).unwrap();
    assert!(!dir.join(VENDORS_DIR).exists());
    assert_eq!(store.repository(url).unwrap(), repo);
    assert_eq!(repo.parent(), Some(dir.join(VENDORS_DIR).as_path()));
    fs::remove_dir(dir.join(VENDORS_DIR)).unwrap();
    let elsewhere = root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.join(VENDORS_DIR)).unwrap();
    for err in [
        store.repository(url).unwrap_err(),
        store.repository_path(url).unwrap_err(),
    ] {
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "config.invalid", "{err:#}");
        assert!(
            format!("{err:#}").contains("does not follow a link"),
            "{err:#}"
        );
    }
    fs::remove_dir_all(&root).unwrap();
}
