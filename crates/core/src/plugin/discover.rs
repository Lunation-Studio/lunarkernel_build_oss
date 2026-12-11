// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

use super::{MANIFEST_FILE, Manifest, Origin, Plugin, ResolvedEntry};
use crate::config::renamed_toml_key;
use crate::infra::error::ConfigError;
use crate::infra::runner::is_executable_file;
use lunar_plugin_api::SCHEMA_VERSION;

/// The plugin search directories of the project: `[plugins] paths`
/// relative to the project root. A directory named twice is searched once.
pub fn search_dirs(project_root: &Path, paths: &[String]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in paths.iter().map(|path| project_root.join(path)) {
        let dir = std::path::absolute(&dir).unwrap_or(dir);
        let key = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if !seen.contains(&key) {
            seen.push(key);
            dirs.push(dir);
        }
    }
    dirs
}

pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn problem(dir: &Path, message: impl std::fmt::Display) -> anyhow::Error {
    ConfigError::new(format!("{}: {message}", dir.join(MANIFEST_FILE).display())).into()
}

/// Reads and checks one plugin directory of the project. Only a vendor's
/// plugin may have a `cargo` entry or an `embed` hook.
pub fn load(dir: &Path) -> Result<Plugin> {
    let path = dir.join(MANIFEST_FILE);
    let text = fs::read_to_string(&path).map_err(|err| problem(dir, err))?;
    let plugin = parse(dir, text, Origin::Project)?;
    super::vendor::no_cargo_entry(dir, &plugin.manifest)?;
    super::hook::no_project_embed(dir, &plugin.manifest)?;
    super::gates::no_project_stage(dir, &plugin.manifest)?;
    Ok(plugin)
}

/// Checks the `plugin.toml` text `text` of the plugin directory `dir`.
pub fn parse(dir: &Path, text: String, origin: Origin) -> Result<Plugin> {
    let manifest = check_at(
        dir,
        dir.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
        &text,
        matches!(origin, Origin::Project),
    )?;
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    Ok(Plugin {
        name: manifest.name.clone(),
        dir,
        manifest,
        manifest_text: text,
        origin,
        extracted: None,
    })
}

/// Checks the `plugin.toml` text `text` of the plugin directory `dir`
/// (which messages name, and whose last component is the plugin's name).
pub fn check(dir: &Path, text: &str) -> Result<Manifest> {
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    check_named(dir, &dir_name, text)
}

/// [`check`] for a plugin whose directory is named `dir_name`, where `dir`
/// is only what messages name (a vendor plugin's label, say).
pub fn check_named(dir: &Path, dir_name: &str, text: &str) -> Result<Manifest> {
    check_at(dir, dir_name, text, false)
}

fn check_at(dir: &Path, dir_name: &str, text: &str, project: bool) -> Result<Manifest> {
    let manifest: Manifest = toml::from_str(text).map_err(|err| {
        let renamed = renamed_toml_key(
            text,
            &err,
            None,
            &[("schema_version", "schema"), ("summary", "description")],
        );
        problem(dir, renamed.as_deref().unwrap_or(err.message()))
    })?;
    if manifest.schema != SCHEMA_VERSION {
        return Err(problem(
            dir,
            format!(
                "schema {} is not supported (this lunar reads {SCHEMA_VERSION})",
                manifest.schema
            ),
        ));
    }
    if !valid_name(&manifest.name) {
        return Err(problem(
            dir,
            format!(
                "name {:?} must match ^[a-z0-9][a-z0-9-]{{0,62}}$",
                manifest.name
            ),
        ));
    }
    if manifest.name != dir_name {
        return Err(problem(
            dir,
            format!(
                "name {:?} must be the directory name {dir_name:?}",
                manifest.name
            ),
        ));
    }
    if manifest.version.trim().is_empty() {
        return Err(problem(dir, "version must not be empty"));
    }
    // What the file writes, which the parsed manifest cannot tell from a
    // default: an [entry] table, and the keys only a run reads.
    let written = text.parse::<toml::Table>().unwrap_or_default();
    let entry_written = written.contains_key("entry");
    let run_keys: Vec<&str> = ["permission", "timeout"]
        .into_iter()
        .filter(|key| written.contains_key(*key))
        .collect();
    let mut key_problems = super::keys::manifest_problems(&manifest, entry_written, &run_keys);
    key_problems.extend(super::hook::manifest_problems(&manifest));
    key_problems.extend(super::gates::manifest_problems(&manifest));
    key_problems.extend(super::inspect_table::manifest_problems(&manifest));
    key_problems.extend(super::requires::manifest_problems(&manifest));
    key_problems.extend(super::command::manifest_problems(
        &manifest, &written, project,
    ));
    if !key_problems.is_empty() {
        return Err(problem(dir, key_problems.join("; ")));
    }
    if let Some(timeout) = manifest.timeout
        && !(1..=super::MAX_TIMEOUT).contains(&timeout)
    {
        return Err(problem(
            dir,
            format!(
                "timeout {timeout} must be a number of seconds from 1 to {}",
                super::MAX_TIMEOUT
            ),
        ));
    }
    match (
        &manifest.entry.bin,
        &manifest.entry.exec,
        &manifest.entry.cargo,
    ) {
        (Some(bin), None, None) => {
            if bin.is_empty() || bin.contains('/') {
                return Err(problem(
                    dir,
                    format!("entry.bin {bin:?} must be a plain file name"),
                ));
            }
        }
        (None, Some(exec), None) => {
            let Some(first) = exec.first() else {
                return Err(problem(dir, "entry.exec must not be empty"));
            };
            let relative = Path::new(first);
            if first.is_empty()
                || !relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
            {
                return Err(problem(
                    dir,
                    format!(
                        "entry.exec[0] {first:?} must be a path inside the plugin directory (relative, no ..)"
                    ),
                ));
            }
        }
        (None, None, Some(package)) => {
            if !valid_package(package) {
                return Err(problem(
                    dir,
                    format!(
                        "entry.cargo {package:?} must be a Cargo package name (letters, digits, '-' and '_', at most 64)"
                    ),
                ));
            }
        }
        // Without [entry] the plugin only registers keys: the key rules
        // below require some and forbid what only a run reads.
        (None, None, None) if !entry_written => {}
        _ => {
            return Err(problem(
                dir,
                "[entry] needs exactly one of bin, exec and cargo",
            ));
        }
    }
    Ok(manifest)
}

/// Whether `name` is a Cargo package name that `cargo build -p` takes as
/// it is: ASCII letters, digits, `-` and `_`, starting with a letter, at
/// most 64 characters.
pub fn valid_package(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

/// Whether `name` is the hidden directory that `lunar plugin new` writes a
/// plugin into before it moves it into place (`.<name>.<pid>.<n>.new`).
pub(crate) fn is_staging(name: &std::ffi::OsStr) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.to_str()
        .and_then(|name| name.strip_prefix('.')?.strip_suffix(".new"))
        .and_then(|rest| {
            let mut fields = rest.rsplitn(3, '.');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
        .is_some_and(|(attempt, pid, plugin)| digits(attempt) && digits(pid) && valid_name(plugin))
}

/// Every plugin of the search directories, sorted by name. Missing
/// directories are skipped, and so are the staging directories of
/// `lunar plugin new`; a name found twice is a configuration error.
pub fn discover(dirs: &[PathBuf]) -> Result<Vec<Plugin>> {
    let mut found: BTreeMap<String, Plugin> = BTreeMap::new();
    for root in dirs {
        if !root.is_dir() {
            continue;
        }
        let mut entries: Vec<PathBuf> = fs::read_dir(root)
            .map_err(|err| ConfigError::new(format!("cannot read {}: {err}", root.display())))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                !path.file_name().is_some_and(is_staging)
                    && path.is_dir()
                    && path.join(MANIFEST_FILE).is_file()
            })
            .collect();
        entries.sort();
        for dir in entries {
            let plugin = load(&dir)?;
            if let Some(other) = found.get(&plugin.name) {
                return Err(ConfigError::new(format!(
                    "plugin {} is defined twice: {} and {}",
                    plugin.name,
                    other.dir.display(),
                    plugin.dir.display()
                ))
                .into());
            }
            found.insert(plugin.name.clone(), plugin);
        }
    }
    Ok(found.into_values().collect())
}

/// The project's own plugins (`[plugins] paths`): the plugins that win
/// over a vendor's plugin of the same name (project override).
pub fn own_plugins(project: &crate::config::Project) -> Result<Vec<Plugin>> {
    discover(&search_dirs(&project.root, &project.config.plugins.paths))
}

fn dir_list(dirs: &[PathBuf]) -> String {
    dirs.iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn find(dirs: &[PathBuf], name: &str) -> Result<Plugin> {
    discover(dirs)?
        .into_iter()
        .find(|plugin| plugin.name == name)
        .ok_or_else(|| {
            ConfigError::new(format!(
                "no plugin named {name} in the project's plugin directories ({}: [plugins] paths in lunar.toml) or its vendors' (the vendor list of lunar.toml)",
                dir_list(dirs)
            ))
            .into()
        })
}

/// Finds the program of a plugin's entry: a `bin` next to `exe_dir` (the
/// directory of the lunar binary) or in PATH, an `exec` inside the plugin
/// directory. A `cargo` entry is built, not found: `lunar plugin run`
/// builds it ([`super::cargo`]), so it is an error here.
pub fn resolve_entry(plugin: &Plugin, exe_dir: Option<&Path>) -> Result<ResolvedEntry> {
    let entry = &plugin.manifest.entry;
    if entry.is_empty() {
        return Err(super::keys::no_entry_error(plugin).into());
    }
    if let Some(package) = &entry.cargo {
        return Err(ConfigError::new(format!(
            "the entry of plugin {} is the Cargo package {package}, which `lunar plugin run` builds",
            plugin.name
        ))
        .into());
    }
    if let Some(bin) = &entry.bin {
        let mut candidates: Vec<PathBuf> = exe_dir.map(|d| d.join(bin)).into_iter().collect();
        if let Some(path) = std::env::var_os("PATH") {
            candidates.extend(std::env::split_paths(&path).map(|d| d.join(bin)));
        }
        // Absolute: the entry starts in the run directory, where a relative
        // PATH entry names another file.
        return candidates
            .into_iter()
            .find(|path| is_executable_file(path))
            .map(|program| ResolvedEntry {
                program: std::path::absolute(&program).unwrap_or(program),
                args: Vec::new(),
            })
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "the entry binary {bin} of plugin {} is neither next to lunar ({}) nor in PATH; build it with `cargo build -p {bin}` (add --release for a release lunar)",
                    plugin.name,
                    exe_dir.map_or("-".to_string(), |d| d.display().to_string())
                ))
                .into()
            });
    }
    let exec = entry.exec.as_deref().unwrap_or_default();
    let program = plugin.dir.join(&exec[0]);
    if !is_executable_file(&program) {
        return Err(ConfigError::new(format!(
            "the entry {} of plugin {} is not an executable file",
            program.display(),
            plugin.name
        ))
        .into());
    }
    Ok(ResolvedEntry {
        program,
        args: exec[1..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/plugin-discover")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plugin(root: &Path, dir: &str, manifest: &str) -> PathBuf {
        let dir = root.join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MANIFEST_FILE), manifest).unwrap();
        dir
    }

    fn manifest(name: &str, entry: &str) -> String {
        format!(
            "schema = 1\nname = \"{name}\"\nversion = \"1\"\ndescription = \"s\"\n\n[entry]\n{entry}\n"
        )
    }

    fn config_error(result: Result<impl std::fmt::Debug>) -> String {
        let err = result.unwrap_err();
        assert!(err.chain().any(|c| c.is::<ConfigError>()), "{err:#}");
        format!("{err:#}")
    }

    #[test]
    fn plugins_are_found_in_every_path_and_missing_paths_are_skipped() {
        let root = scratch("found");
        plugin(
            &root.join("a"),
            "one",
            &manifest("one", "bin = \"lunar-one\""),
        );
        plugin(
            &root.join("b"),
            "two",
            &manifest("two", "exec = [\"run.sh\", \"-x\"]"),
        );
        fs::create_dir_all(root.join("b/not-a-plugin")).unwrap();
        // What an interrupted `lunar plugin new` leaves.
        plugin(
            &root.join("b"),
            ".three.1.0.new",
            &manifest("three", "bin = \"x\""),
        );
        for (name, staging) in [
            (".three.1.0.new", true),
            (".a-b.42.17.new", true),
            (".probe.new", false),
            (".probe.x.0.new", false),
            (".Probe.1.0.new", false),
            ("three.1.0.new", false),
            (".three.1.0.old", false),
        ] {
            assert_eq!(is_staging(std::ffi::OsStr::new(name)), staging, "{name}");
        }
        let dirs = search_dirs(&root, &["a".into(), "b".into(), "missing".into()]);
        let plugins = discover(&dirs).unwrap();
        let names: Vec<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["one", "two"]);
        assert_eq!(plugins[0].entry_label(), "bin:lunar-one");
        assert_eq!(plugins[1].entry_label(), "exec:run.sh");
        assert!(plugins[1].dir.is_absolute());
        assert!(config_error(find(&dirs, "three")).contains("no plugin named three"));
    }

    #[test]
    fn the_same_name_in_two_paths_is_an_error() {
        let root = scratch("twice");
        let first = plugin(&root.join("a"), "one", &manifest("one", "bin = \"x\""));
        let second = plugin(&root.join("b"), "one", &manifest("one", "bin = \"x\""));
        let message = config_error(discover(&search_dirs(&root, &["a".into(), "b".into()])));
        assert!(message.contains(&first.display().to_string()), "{message}");
        assert!(message.contains(&second.display().to_string()), "{message}");
    }

    #[test]
    fn a_directory_named_twice_is_searched_once() {
        let root = scratch("shared-dir");
        plugin(
            &root.join("project/plugins"),
            "own",
            &manifest("own", "bin = \"x\""),
        );
        let project = root.join("project");
        let dirs = search_dirs(&project, &["plugins".into(), "./plugins/".into()]);
        assert_eq!(dirs, [project.join("plugins")]);
        let names: Vec<String> = discover(&dirs)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["own"]);
    }

    #[test]
    fn the_name_must_be_the_directory_name() {
        let root = scratch("name");
        plugin(&root, "one", &manifest("other", "bin = \"x\""));
        assert!(config_error(discover(std::slice::from_ref(&root))).contains("directory name"));
        let root = scratch("bad-name");
        plugin(&root, "One", &manifest("One", "bin = \"x\""));
        assert!(config_error(discover(&[root])).contains("must match"));
    }

    #[test]
    fn only_schema_1_is_read() {
        let root = scratch("schema");
        plugin(
            &root,
            "one",
            &manifest("one", "bin = \"x\"").replace("schema = 1", "schema = 2"),
        );
        assert!(config_error(discover(&[root])).contains("schema 2"));
    }

    #[test]
    fn manifest_schema_version_is_rejected() {
        let root = scratch("old-schema");
        let text = manifest("one", "bin = \"x\"").replace("schema =", "schema_version =");
        let dir = plugin(&root, "one", &text);
        let err = config_error(load(&dir));
        assert!(
            err.contains("`schema_version` was renamed to `schema`"),
            "{err}"
        );
    }

    #[test]
    fn manifest_summary_is_rejected_even_with_description() {
        let root = scratch("old-summary");
        let text = format!("summary = \"old\"\n{}", manifest("one", "bin = \"x\""));
        let dir = plugin(&root, "one", &text);
        let err = config_error(load(&dir));
        assert!(
            err.contains("`summary` was renamed to `description`"),
            "{err}"
        );
    }

    #[test]
    fn exec_must_stay_inside_the_plugin_directory() {
        for exec in ["\"../run.sh\"", "\"/bin/sh\"", "\"a/../../b\""] {
            let root = scratch("exec");
            plugin(&root, "one", &manifest("one", &format!("exec = [{exec}]")));
            assert!(
                config_error(discover(&[root])).contains("inside the plugin directory"),
                "{exec}"
            );
        }
    }

    #[test]
    fn manifests_are_strict() {
        for entry in [
            "bin = \"x\"\nexec = [\"y\"]",
            "",
            "exec = []",
            "bin = \"a/b\"",
            "bin = \"x\"\nrequires = 1",
        ] {
            let root = scratch("strict");
            plugin(&root, "one", &manifest("one", entry));
            config_error(discover(&[root]));
        }
    }

    #[test]
    fn the_permission_defaults_to_sandbox_and_is_one_of_three() {
        let root = scratch("permission");
        plugin(&root, "one", &manifest("one", "bin = \"x\""));
        let plugins = discover(std::slice::from_ref(&root)).unwrap();
        assert_eq!(
            plugins[0].manifest.permission,
            super::super::Permission::Sandbox
        );
        for (level, permission) in [
            ("sandbox", super::super::Permission::Sandbox),
            ("network", super::super::Permission::Network),
            ("host", super::super::Permission::Host),
        ] {
            let root = scratch("permission-level");
            let text = manifest("one", "bin = \"x\"").replace(
                "schema = 1\n",
                &format!("schema = 1\npermission = \"{level}\"\n"),
            );
            plugin(&root, "one", &text);
            let plugins = discover(&[root]).unwrap();
            assert_eq!(plugins[0].manifest.permission, permission, "{level}");
        }
        for level in ["none", "root", "Host"] {
            let root = scratch("permission-bad");
            let text = manifest("one", "bin = \"x\"").replace(
                "schema = 1\n",
                &format!("schema = 1\npermission = \"{level}\"\n"),
            );
            plugin(&root, "one", &text);
            assert!(
                config_error(discover(&[root])).contains("permission"),
                "{level}"
            );
        }
    }

    #[test]
    fn only_a_vendor_plugin_may_have_an_embed_hook() {
        let text = "schema = 1\nname = \"emb\"\nversion = \"1\"\nhooks = [\"embed\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
        // A vendor's plugin (checked without the project's rules) may.
        let manifest = check(Path::new("plugins/emb"), text).unwrap();
        assert_eq!(manifest.hooks, [lunar_plugin_api::Stage::Embed]);
        // The project's may not, nor may it hide it among other hooks.
        let root = scratch("embed");
        plugin(&root, "emb", text);
        let err = config_error(discover(std::slice::from_ref(&root)));
        assert!(
            err.contains("hooks lists embed, which only a vendor's plugin may"),
            "{err}"
        );
        plugin(
            &root,
            "emb",
            &text.replace("[\"embed\"]", "[\"plan\", \"embed\"]"),
        );
        assert!(config_error(discover(std::slice::from_ref(&root))).contains("hooks lists embed"));
        plugin(&root, "emb", &text.replace("[\"embed\"]", "[\"plan\"]"));
        assert_eq!(discover(std::slice::from_ref(&root)).unwrap().len(), 1);
    }

    #[test]
    fn a_cargo_entry_names_a_package() {
        let dir = Path::new("/repo/one");
        let text = manifest("one", "cargo = \"lunar-plugin-one\"");
        let origin = Origin::Vendor {
            id: "lunar".to_string(),
            owner: "lunar".to_string(),
            url: "https://example.com/org/vendor".to_string(),
            path: "one".to_string(),
            commit: "0".repeat(40),
        };
        let found = parse(dir, text.clone(), origin).unwrap();
        assert_eq!(found.entry_label(), "cargo:lunar-plugin-one");
        assert_eq!(
            found.manifest.entry.cargo.as_deref(),
            Some("lunar-plugin-one")
        );
        // Built by `plugin run`, never found.
        assert!(config_error(resolve_entry(&found, None)).contains("lunar plugin run"));
        // Only a vendor's plugin may have one: not the project's.
        let root = scratch("cargo");
        plugin(&root, "one", &text);
        assert!(
            config_error(discover(std::slice::from_ref(&root)))
                .contains("only a vendor's plugin may have a cargo entry"),
        );
        for package in ["", "-x", "1x", "a/b", "a b", "../x", &"x".repeat(65)] {
            let text = manifest("one", &format!("cargo = {package:?}"));
            assert!(
                config_error(check(dir, &text)).contains("Cargo package name"),
                "{package:?}"
            );
        }
        for entry in [
            "cargo = \"x\"\nbin = \"x\"",
            "cargo = \"x\"\nexec = [\"x\"]",
        ] {
            assert!(
                config_error(check(dir, &manifest("one", entry)))
                    .contains("exactly one of bin, exec and cargo"),
                "{entry}"
            );
        }
    }

    #[test]
    fn entries_are_resolved() {
        let root = scratch("resolve");
        let dir = plugin(
            &root,
            "one",
            &manifest("one", "exec = [\"run.sh\", \"-x\"]"),
        );
        let plugins = discover(std::slice::from_ref(&root)).unwrap();
        assert!(config_error(resolve_entry(&plugins[0], None)).contains("not an executable"));
        fs::write(dir.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let entry = resolve_entry(&plugins[0], None).unwrap();
        assert_eq!(entry.program, plugins[0].dir.join("run.sh"));
        assert_eq!(entry.args, ["-x"]);

        let root = scratch("resolve-bin");
        plugin(
            &root,
            "two",
            &manifest("two", "bin = \"lunar-plugin-nowhere\""),
        );
        let plugins = discover(std::slice::from_ref(&root)).unwrap();
        let message = config_error(resolve_entry(&plugins[0], Some(&root)));
        assert!(
            message.contains("cargo build -p lunar-plugin-nowhere"),
            "{message}"
        );
        fs::write(root.join("lunar-plugin-nowhere"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            root.join("lunar-plugin-nowhere"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let entry = resolve_entry(&plugins[0], Some(&root)).unwrap();
        assert_eq!(entry.program, root.join("lunar-plugin-nowhere"));
    }
}
