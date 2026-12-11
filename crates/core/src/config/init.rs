// SPDX-License-Identifier: Apache-2.0
//! `lunar init`: write the files of a new project from lunar's templates
//! ([`project_template`]) into a directory. Only missing files are written;
//! a file that exists is never replaced, so running it in a project adds a
//! source and nothing else. It reads no network and writes no lock.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

use super::staging::Temp;
use super::trust::TRUST_FILE;
use super::{PROJECT_FILE, SOURCES_DIR, TOOLCHAINS_FILE, link_refused, source_file};
use crate::infra::error::ConfigError;
use crate::tool::project_template;

/// What `lunar init` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Init {
    /// The project directory.
    pub root: PathBuf,
    /// The files written, relative to `root`, in the order written.
    pub written: Vec<String>,
    /// The files that existed and were left alone, relative to `root`.
    pub kept: Vec<String>,
}

/// Writes the files of a new project into `root` (created when missing):
/// `lunar.toml`, `trust.toml`, `toolchains.toml` and `sources/<id>.toml` for
/// each id of `sources`, or for every source template when `sources` is
/// empty. An id lunar has no template of is `source.unknown`, and a
/// `sources/` that is a symbolic link is `config.link`; nothing is written
/// then.
pub fn init(root: &Path, sources: &[String]) -> Result<Init> {
    for id in sources {
        if project_template::source(id).is_none() {
            return Err(ConfigError::new(format!("lunar has no template of source {id:?}"))
                .with_code("source.unknown")
                .with_hint(format!(
                    "name one of lunar's source templates ({}); a source of your own is a sources/<id>.toml you write",
                    project_template::source_ids()
                ))
                .with_next("lunar init --help")
                .into());
        }
    }
    fs::create_dir_all(root).with_context(|| format!("cannot create {}", root.display()))?;
    let lunar_toml =
        project_template::LUNAR_TOML.replacen(PROJECT_PLACEHOLDER, &project_name(root), 1);
    let mut files: Vec<(String, &str)> = vec![
        (PROJECT_FILE.to_string(), &lunar_toml),
        (TRUST_FILE.to_string(), project_template::TRUST_TOML),
        (TOOLCHAINS_FILE.to_string(), project_template::TOOLCHAINS),
    ];
    for (id, text) in project_template::SOURCES {
        if sources.is_empty() || sources.iter().any(|s| s == id) {
            files.push((source_file(id), text));
        }
    }
    let dir = root.join(SOURCES_DIR);
    if fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(link_refused(SOURCES_DIR, "lunar init").into());
    }
    if files.iter().any(|(name, _)| name.starts_with(SOURCES_DIR)) {
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut done = Init {
        root: root.to_path_buf(),
        written: Vec::new(),
        kept: Vec::new(),
    };
    for (name, text) in files {
        if write_new(&root.join(&name), text)? {
            done.written.push(name);
        } else {
            done.kept.push(name);
        }
    }
    Ok(done)
}

/// The placeholder of `[release] name` in the `lunar.toml` template.
const PROJECT_PLACEHOLDER: &str = "{project}";

/// `[release] name` of a new project in `root` (which exists): the name of
/// the directory in lower case, each character that `uname -r` does not take
/// as `-`, without leading characters other than letters and digits;
/// `kernel` when nothing is left.
fn project_name(root: &Path) -> String {
    let dir = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let name: String = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if crate::build::release::is_uname_char(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    if name.is_empty() {
        "kernel".to_string()
    } else {
        name.to_string()
    }
}

/// Writes `text` to `path` unless something is there already (a file, a
/// directory or a link, even a dangling one): `false` then, and `path` is
/// left alone. The text is written in full next to `path` before it is
/// linked there, so a failed or interrupted write leaves no part of it at
/// `path` for a later run to keep.
fn write_new(path: &Path, text: &str) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
    Temp::write(path, text, 0o666)?.place_new(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Project;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-init-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_new_project_gets_every_template_and_loads() {
        let root = scratch("new").join("project");
        let done = init(&root, &[]).unwrap();
        assert_eq!(
            done.written,
            [
                "lunar.toml",
                "trust.toml",
                "toolchains.toml",
                "sources/android12-5.10.toml",
                "sources/android13-5.15.toml",
                "sources/android14-6.1.toml",
                "sources/android15-6.6.toml",
                "sources/android16-6.12.toml",
                "sources/android17-6.18.toml",
            ]
        );
        assert!(done.kept.is_empty());
        let lunar_toml = fs::read_to_string(root.join("lunar.toml")).unwrap();
        assert!(
            lunar_toml.contains("\nname = \"project\"\n"),
            "{lunar_toml}"
        );
        // Nothing is left of the files written next to their place.
        for dir in [root.clone(), root.join("sources")] {
            for entry in fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().ends_with(".tmp"), "{name:?}");
            }
        }
        // It loads once it names its vendor, as its lunar.toml says.
        let err = Project::load(&root).unwrap_err().to_string();
        assert!(err.contains("lunar.toml: vendor is missing"), "{err}");
        let lunar_toml = fs::read_to_string(root.join("lunar.toml")).unwrap();
        let named = lunar_toml.replace(
            "[release]",
            "vendor = [{ id = \"lunar\", local = \"../vendor\", url = \"https://example.com/vendor.git\" }]\n\n[release]",
        );
        fs::write(root.join("lunar.toml"), named).unwrap();
        let project = Project::load(&root).unwrap();
        assert_eq!(project.sources.len(), 6);
        // The template URLs need no trust; the vendor does.
        let lock = crate::config::lock::Lock::load(&root).unwrap();
        let required = crate::config::trust::required(&project, &lock);
        let kinds: Vec<&str> = required.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, ["vendor"], "{required:#?}");
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn the_release_name_is_the_directory_name_as_uname_takes_it() {
        let root = scratch("named").join("My Kernel_2");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(project_name(&root), "my-kernel_2");
        let root = scratch("dotted").join(".x");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(project_name(&root), "x");
        let root = scratch("empty").join("__");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(project_name(&root), "kernel");
    }

    #[test]
    fn existing_files_are_kept_and_a_source_is_added() {
        let root = scratch("existing");
        init(&root, &["android16-6.12".to_string()]).unwrap();
        fs::write(root.join("toolchains.toml"), "# mine\n").unwrap();
        let done = init(
            &root,
            &["android16-6.12".to_string(), "android15-6.6".to_string()],
        )
        .unwrap();
        assert_eq!(done.written, ["sources/android15-6.6.toml"]);
        assert_eq!(
            done.kept,
            [
                "lunar.toml",
                "trust.toml",
                "toolchains.toml",
                "sources/android16-6.12.toml"
            ]
        );
        assert_eq!(
            fs::read_to_string(root.join("toolchains.toml")).unwrap(),
            "# mine\n"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_in_the_way_is_kept_and_not_followed() {
        let root = scratch("link");
        fs::create_dir_all(&root).unwrap();
        let target = root.join("elsewhere.toml");
        std::os::unix::fs::symlink(&target, root.join("lunar.toml")).unwrap();
        let done = init(&root, &["android16-6.12".to_string()]).unwrap();
        assert!(done.kept.contains(&"lunar.toml".to_string()));
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_linked_sources_directory_is_refused() {
        let root = scratch("linked-sources");
        let target = scratch("linked-sources-target");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.join("sources")).unwrap();
        let err = init(&root, &["android16-6.12".to_string()]).unwrap_err();
        assert_eq!(crate::infra::error::error_report(&err).code, "config.link");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert!(!root.join("lunar.toml").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn an_unknown_source_writes_nothing() {
        let root = scratch("unknown");
        let err = init(&root, &["vendor-x".to_string()]).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "source.unknown"
        );
        assert!(!root.exists());
    }
}
