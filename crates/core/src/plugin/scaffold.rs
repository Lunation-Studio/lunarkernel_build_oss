// SPDX-License-Identifier: Apache-2.0
//! `lunar plugin new`: a new plugin of the project, written from lunar's
//! templates ([`plugin_template`]) into the first directory of
//! `[plugins] paths`. The files are written into a hidden directory next to
//! the plugin's and moved into place together, so a failed or interrupted
//! run leaves no half-written plugin; nothing that exists is replaced.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

use super::MANIFEST_FILE;
use super::discover::{search_dirs, valid_name};
use crate::config::PROJECT_FILE;
use crate::infra::error::{ConfigError, location};
use crate::tool::plugin_template;

/// What `lunar plugin new` wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewPlugin {
    pub name: String,
    /// The plugin directory.
    pub dir: PathBuf,
    /// The files written, relative to `dir`.
    pub files: Vec<String>,
    /// Whether it is the Rust template (`--rust`).
    pub rust: bool,
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn taken(name: &str, path: &Path) -> anyhow::Error {
    ConfigError::new(format!(
        "{} exists; lunar plugin new does not replace anything",
        path.display()
    ))
    .with_code("plugin.exists")
    .with_hint(format!(
        "pick another name, or work on the plugin {name} that is there"
    ))
    .with_next(format!("lunar plugin show {name}"))
    .into()
}

/// Writes the plugin `name` into the first directory of `paths` (the
/// project's `[plugins] paths`, relative to `project_root`), from the shell
/// template or, with `rust`, the Rust one. A name that is not a plugin name
/// is `cli.argument_invalid`; a plugin of that name in any of the
/// directories, or anything at the new plugin's path, is `plugin.exists`.
pub fn create(project_root: &Path, paths: &[String], name: &str, rust: bool) -> Result<NewPlugin> {
    if !valid_name(name) {
        return Err(ConfigError::new(format!("{name:?} is not a plugin name"))
            .with_code("cli.argument_invalid")
            .with_hint(
                "a plugin name is lower-case ASCII letters, digits and '-', starting with a letter or digit, at most 63 characters",
            )
            .with_next("lunar plugin new --help")
            .into());
    }
    let dirs = search_dirs(project_root, paths);
    let Some(parent) = dirs.first() else {
        return Err(ConfigError::new(
            "[plugins] paths is empty, so the project has no directory for its plugins",
        )
        .with_code("config.invalid")
        .with_at(location(PROJECT_FILE, None, Some("plugins.paths")))
        .with_hint("name a directory in [plugins] paths of lunar.toml, such as \"plugins\"")
        .into());
    };
    let dir = parent.join(name);
    if exists(&dir) {
        return Err(taken(name, &dir));
    }
    if let Some(other) = dirs[1..]
        .iter()
        .map(|other| other.join(name))
        .find(|other| exists(&other.join(MANIFEST_FILE)))
    {
        return Err(taken(name, &other));
    }
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let template = if rust {
        plugin_template::RUST
    } else {
        plugin_template::SHELL
    };
    let staging = Staging::create(parent, name)?;
    for file in template {
        let path = staging.path().join(file.path);
        if let Some(sub) = path.parent() {
            fs::create_dir_all(sub).with_context(|| format!("cannot create {}", sub.display()))?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if file.executable { 0o777 } else { 0o666 })
            .open(&path)
            .and_then(|mut out| {
                out.write_all(file.text.replace(plugin_template::NAME, name).as_bytes())?;
                out.sync_all()
            })
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    staging.place(&dir).map_err(|err| match err {
        Placed::Taken => taken(name, &dir),
        Placed::Failed(err) => err,
    })?;
    Ok(NewPlugin {
        name: name.to_string(),
        dir,
        files: template.iter().map(|file| file.path.to_string()).collect(),
        rust,
    })
}

/// The hidden directory the files are written into first, removed when
/// dropped unless it was moved into place.
struct Staging {
    path: Option<PathBuf>,
}

enum Placed {
    /// Something appeared at the plugin's path meanwhile.
    Taken,
    Failed(anyhow::Error),
}

impl Staging {
    fn create(parent: &Path, name: &str) -> Result<Self> {
        for attempt in 0..100 {
            // A name that discovery skips (discover::is_staging).
            let path = parent.join(format!(".{name}.{}.{attempt}.new", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path: Some(path) }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot create {}", path.display()));
                }
            }
        }
        anyhow::bail!(
            "cannot find a free name for a directory in {}",
            parent.display()
        )
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("not moved yet")
    }

    /// Renames the directory to `target`, which must not exist.
    fn place(mut self, target: &Path) -> Result<(), Placed> {
        if exists(target) {
            return Err(Placed::Taken);
        }
        let path = self.path.take().expect("not moved yet");
        match fs::rename(&path, target) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = crate::infra::home::remove_tree(&path);
                match err.kind() {
                    ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty => Err(Placed::Taken),
                    _ => Err(Placed::Failed(anyhow::Error::new(err).context(format!(
                        "cannot move {} to {}",
                        path.display(),
                        target.display()
                    )))),
                }
            }
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = crate::infra::home::remove_tree(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lunar-scaffold-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_plugin_is_written_whole_and_loads() {
        let root = scratch("new");
        for rust in [false, true] {
            let name = if rust { "demo-rs" } else { "demo" };
            let done = create(&root, &["plugins".to_string()], name, rust).unwrap();
            assert_eq!(done.dir, root.join("plugins").join(name));
            for file in &done.files {
                let text = fs::read_to_string(done.dir.join(file)).unwrap();
                assert!(!text.contains(plugin_template::NAME), "{file}");
            }
            let plugin = crate::plugin::discover::load(&done.dir).unwrap();
            assert_eq!(plugin.name, name);
            assert_eq!(plugin.manifest.timeout, Some(600));
            if !rust {
                let mode = fs::metadata(done.dir.join("run.sh"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o111, 0o111 & !umask_bits(), "{mode:o}");
                assert!(crate::infra::runner::is_executable_file(
                    &done.dir.join("run.sh")
                ));
            }
        }
        // Nothing is left of the staging directories.
        for entry in fs::read_dir(root.join("plugins")).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with('.'), "{name:?}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The execute bits that the umask takes away.
    fn umask_bits() -> u32 {
        let probe = std::env::temp_dir().join(format!("lunar-umask-{}", std::process::id()));
        let _ = fs::remove_file(&probe);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o777)
            .open(&probe)
            .unwrap();
        let mode = fs::metadata(&probe).unwrap().permissions().mode();
        fs::remove_file(&probe).unwrap();
        0o111 & !mode
    }

    #[test]
    fn nothing_that_exists_is_replaced() {
        let root = scratch("taken");
        let paths = ["plugins".to_string(), "more".to_string()];
        // A file, an empty directory and a dangling link at the path.
        fs::create_dir_all(root.join("plugins")).unwrap();
        fs::write(root.join("plugins/file"), "x").unwrap();
        fs::create_dir(root.join("plugins/empty")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", root.join("plugins/link")).unwrap();
        for name in ["file", "empty", "link"] {
            let err = create(&root, &paths, name, false).unwrap_err();
            let config = err.downcast_ref::<ConfigError>().unwrap();
            assert_eq!(config.details.code, Some("plugin.exists"), "{name}");
        }
        assert_eq!(fs::read_to_string(root.join("plugins/file")).unwrap(), "x");
        // A plugin of the name in another directory of [plugins] paths.
        fs::create_dir_all(root.join("more/other")).unwrap();
        fs::write(root.join("more/other/plugin.toml"), "").unwrap();
        let err = create(&root, &paths, "other", false).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ConfigError>().unwrap().details.code,
            Some("plugin.exists")
        );
        assert!(!root.join("plugins/other").exists());
        // Names and an empty [plugins] paths.
        for bad in ["", "Demo", "-x", "a/b", "..", &"x".repeat(64)] {
            let err = create(&root, &paths, bad, false).unwrap_err();
            assert_eq!(
                err.downcast_ref::<ConfigError>().unwrap().details.code,
                Some("cli.argument_invalid"),
                "{bad}"
            );
        }
        let err = create(&root, &[], "demo", false).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ConfigError>().unwrap().details.code,
            Some("config.invalid")
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
