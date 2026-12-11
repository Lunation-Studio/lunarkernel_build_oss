// SPDX-License-Identifier: Apache-2.0
//! Project files that `lunar init` and `lunar sources diff --apply` write:
//! the text goes to a new file next to its place first and is moved there
//! only once it is written in full, so that a failed or interrupted write
//! leaves no part of a file at the path (at most a hidden
//! `.<name>.<pid>.<n>.tmp` beside it).

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// How many names [`Temp::write`] tries before it gives up.
const ATTEMPTS: u32 = 100;

/// A file written next to `target`, removed when dropped unless it was
/// moved into place.
pub(super) struct Temp {
    path: Option<PathBuf>,
}

impl Temp {
    /// Writes `text` to a new file next to `target`, created with `mode`
    /// (before the umask). The file is created, never opened when something
    /// is at its path, so no other file is truncated or followed.
    pub(super) fn write(target: &Path, text: &str, mode: u32) -> Result<Self> {
        let dir = target.parent().context("a project file has a directory")?;
        let base = target
            .file_name()
            .context("a project file has a name")?
            .to_string_lossy()
            .into_owned();
        let mut attempt = 0;
        let (mut out, path) = loop {
            let path = dir.join(format!(".{base}.{}.{attempt}.tmp", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&path)
            {
                Ok(out) => break (out, path),
                Err(err) if err.kind() == ErrorKind::AlreadyExists && attempt < ATTEMPTS => {
                    attempt += 1;
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot create {}", path.display()));
                }
            }
        };
        let temp = Self { path: Some(path) };
        out.write_all(text.as_bytes())
            .and_then(|()| out.sync_all())
            .with_context(|| format!("cannot write {}", temp.path().display()))?;
        Ok(temp)
    }

    pub(super) fn path(&self) -> &Path {
        self.path.as_deref().expect("not moved yet")
    }

    /// Gives the file `permissions` and renames it over `target`.
    pub(super) fn replace(mut self, target: &Path, permissions: fs::Permissions) -> Result<()> {
        let path = self.path.take().expect("not moved yet");
        let result = fs::set_permissions(&path, permissions)
            .and_then(|()| fs::rename(&path, target))
            .with_context(|| format!("cannot replace {}", target.display()));
        if result.is_err() {
            let _ = fs::remove_file(&path);
        }
        result
    }

    /// Links the file at `target` unless something is there already (a
    /// file, a directory or a link, even a dangling one): `false` then, and
    /// `target` is left alone. The file is removed either way.
    pub(super) fn place_new(self, target: &Path) -> Result<bool> {
        match fs::hard_link(self.path(), target) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(err).with_context(|| format!("cannot create {}", target.display())),
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}
