// SPDX-License-Identifier: Apache-2.0
//! The directories that lunar keeps for its user outside any project:
//! below `$XDG_CACHE_HOME/lunar/` the index cache ([`crate::index::cache`]),
//! the cache of the global plugins and LUNAR_HOME outside a project
//! ([`crate::global`]); below `$XDG_DATA_HOME/lunar/` the record of
//! installed lunars ([`crate::tool::registry`]) and the global vendors.
//!
//! What a project holds must never decide what lunar reads or runs from
//! them, and no other user may change them. So each is refused inside the
//! project, below a directory that another user could change, and where it
//! or a file in it belongs to another user or its group or others may
//! write it. Directories are made with mode 0700 through open directories,
//! so that no link is followed.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::infra::error::ConfigError;
use crate::plugin::tree;

/// `$XDG_CACHE_HOME/lunar`, else `$HOME/.cache/lunar` (a relative or
/// empty `XDG_CACHE_HOME` is ignored, as the XDG base directory
/// specification says); `None` when neither is an absolute path.
pub fn cache_base() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_CACHE_HOME")
        .map(|cache| cache.join("lunar"))
        .or_else(|| absolute("HOME").map(|home| home.join(".cache/lunar")))
}

/// How one of the directories is named and refused.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// What the directory holds, as messages name it: `the index cache`.
    pub what: &'static str,
    /// The code of the error that refuses it.
    pub code: &'static str,
    /// The variable that moves it elsewhere: `XDG_CACHE_HOME`.
    pub variable: &'static str,
}

impl Rules {
    /// The error for a directory or file at `path` that lunar cannot use.
    pub fn unusable(&self, message: impl Into<String>, path: &Path) -> ConfigError {
        ConfigError::new(message)
            .with_code(self.code)
            .with_exit_code(1)
            .with_hint(format!(
                "{} must be a directory of lunar's user that nobody else may write, outside the project; set {} elsewhere or fix the directory",
                self.what, self.variable
            ))
            .with_next(format!("ls -ld {}", path.display()))
    }

    /// Refuses `dir` inside the project root `project`: the project's
    /// contents would then decide what lunar reads from it.
    pub fn outside(&self, dir: &Path, project: &Path) -> Result<()> {
        let real = resolved(dir).with_context(|| format!("cannot resolve {}", dir.display()))?;
        let project = fs::canonicalize(project)
            .with_context(|| format!("cannot resolve {}", project.display()))?;
        if real.starts_with(&project) {
            return Err(self
                .unusable(
                    format!(
                        "{} {} is inside the project {}; lunar keeps it outside any project",
                        self.what,
                        real.display(),
                        project.display()
                    ),
                    dir,
                )
                .into());
        }
        Ok(())
    }

    /// Refuses `dir` below a directory that another user could change:
    /// one that belongs to neither root nor lunar's user, or that others
    /// may write without the sticky bit. Such a user could swap a part of
    /// the path between lunar's checks and its use of the path. Both the
    /// path as written and where it leads are checked; its group may write
    /// a directory (a umask of 0002 makes them so).
    pub fn safe_ancestors(&self, dir: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let real = resolved(dir).with_context(|| format!("cannot resolve {}", dir.display()))?;
        let uid = tree::euid();
        for path in [dir, real.as_path()] {
            for ancestor in path.ancestors() {
                let metadata = match fs::symlink_metadata(ancestor) {
                    Ok(metadata) => metadata,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("cannot inspect {}", ancestor.display()));
                    }
                };
                // A link can only be swapped through the directory that
                // holds it, which is checked next; where it leads is `real`.
                if !metadata.is_dir() {
                    continue;
                }
                let why = if metadata.uid() != 0 && metadata.uid() != uid {
                    format!(
                        "belongs to user {}, not to root or lunar's user {uid}",
                        metadata.uid()
                    )
                } else if metadata.mode() & 0o002 != 0 && metadata.mode() & 0o1000 == 0 {
                    format!(
                        "others may write it (mode {:04o})",
                        metadata.mode() & 0o7777
                    )
                } else {
                    continue;
                };
                return Err(self
                    .unusable(
                        format!(
                            "{}, which holds {}, {why}; another user could replace the cache",
                            ancestor.display(),
                            self.what
                        ),
                        ancestor,
                    )
                    .into());
            }
        }
        Ok(())
    }

    /// Requires the directory or file `handle` at `path` to belong to
    /// lunar's user and to be writable by nobody else.
    pub fn own(&self, handle: &File, path: &Path) -> Result<()> {
        if let Some(why) =
            tree::not_own(handle).with_context(|| format!("cannot inspect {}", path.display()))?
        {
            return Err(self
                .unusable(format!("{}: {why}", path.display()), path)
                .into());
        }
        Ok(())
    }

    /// Opens the directory `path` without following a link at its end and
    /// requires it to be lunar's user's alone; `None` when it does not
    /// exist.
    pub fn own_dir(&self, path: &Path) -> Result<Option<File>> {
        match tree::open_dir(path) {
            Ok(handle) => {
                self.own(&handle, path)?;
                Ok(Some(handle))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(self
                .unusable(
                    format!(
                        "cannot open {} (lunar does not follow a link there): {err}",
                        path.display()
                    ),
                    path,
                )
                .into()),
        }
    }

    /// Opens the directory `name` below `parent` (at `path`), made with
    /// mode 0700 when missing, and requires it to be lunar's user's alone;
    /// a link there is refused, never followed.
    pub fn own_child(&self, parent: &File, name: &str, path: &Path) -> Result<File> {
        tree::own_child_dir(parent, name.as_ref(), 0o700, tree::Guard::Own).map_err(|err| {
            self.unusable(
                format!(
                    "{}: {err} (lunar does not follow a link there)",
                    path.display()
                ),
                path,
            )
            .into()
        })
    }

    /// Opens the directory `name` below `parent` (at `path`) without
    /// making it, and requires it to be lunar's user's alone; `None` when
    /// it does not exist. A link there is refused, never followed.
    pub fn existing_child(&self, parent: &File, name: &str, path: &Path) -> Result<Option<File>> {
        match tree::open_child(parent, name.as_ref(), true) {
            Ok(handle) => {
                self.own(&handle, path)?;
                Ok(Some(handle))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(self
                .unusable(
                    format!(
                        "{}: {err} (lunar does not follow a link there)",
                        path.display()
                    ),
                    path,
                )
                .into()),
        }
    }

    /// Makes `dir` and the directories between `base` and it (mode 0700)
    /// where they are missing, through open directories so that no link is
    /// followed, requires each to be lunar's user's alone, and opens `dir`.
    /// `base` (`$XDG_CACHE_HOME`, `$HOME/.cache`) is made the usual way and
    /// not checked; `dir` must lie below it with plain names.
    pub fn make_below(&self, base: &Path, dir: &Path) -> Result<File> {
        let Ok(relative) = dir.strip_prefix(base) else {
            return Err(self
                .unusable(
                    format!("{} is not below {}", dir.display(), base.display()),
                    dir,
                )
                .into());
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(base)
            .with_context(|| format!("cannot create {}", base.display()))?;
        let mut handle =
            File::open(base).with_context(|| format!("cannot open {}", base.display()))?;
        let mut walked = base.to_path_buf();
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return Err(self
                    .unusable(format!("{} is not a plain path", dir.display()), dir)
                    .into());
            };
            walked.push(name);
            handle = self.own_child(&handle, &name.to_string_lossy(), &walked)?;
        }
        Ok(handle)
    }

    /// The checks of a directory that lunar is about to use: no directory
    /// above it that another user could change, outside the project root
    /// `project` (when lunar runs in one), and, where it exists, lunar's
    /// user's alone.
    pub fn check(&self, dir: &Path, project: Option<&Path>) -> Result<()> {
        self.safe_ancestors(dir)?;
        if let Some(project) = project {
            self.outside(dir, project)?;
        }
        self.own_dir(dir)?;
        Ok(())
    }
}

/// `path` with its longest existing ancestor resolved: where it is or
/// would be made.
pub fn resolved(path: &Path) -> io::Result<PathBuf> {
    let mut rest = Vec::new();
    let mut existing = path;
    loop {
        match fs::canonicalize(existing) {
            Ok(mut real) => {
                for part in rest.iter().rev() {
                    real.push(part);
                }
                return Ok(real);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(err);
                };
                rest.push(name.to_os_string());
                existing = parent;
            }
            Err(err) => return Err(err),
        }
    }
}
