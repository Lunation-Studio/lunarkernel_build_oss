// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const HOME_ENV: &str = "LUNAR_HOME";
/// The scratch directory below LUNAR_HOME: hook run directories and
/// locked plugin extractions live there.
pub const TMP_DIR: &str = "tmp";
/// The build trees below LUNAR_HOME: `work/<build>/src` and `out`.
pub const WORK_DIR: &str = "work";
/// The caches below LUNAR_HOME: Git repositories, sources, ccache,
/// toolchains and the other downloads that builds reuse.
pub const CACHE_DIR: &str = "cache";

#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn resolve(explicit: Option<&Path>, project_root: &Path, configured: &str) -> Self {
        if let Some(path) = explicit {
            return Self::new(absolute(path));
        }
        if let Some(value) = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Self::new(absolute(Path::new(&value)));
        }
        Self::new(absolute(&project_root.join(configured)))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("cannot create LUNAR_HOME {}", self.root.display()))
    }

    pub fn join(&self, relative: impl AsRef<Path>) -> Result<PathBuf> {
        let relative = relative.as_ref();
        let inside = relative
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if !inside {
            bail!(
                "refusing to use a path outside LUNAR_HOME: {}",
                relative.display()
            );
        }
        Ok(self.root.join(relative))
    }

    pub fn write(&self, relative: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<PathBuf> {
        let path = self.join(relative)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&path, contents).with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path)
    }

    pub fn read_to_string(&self, relative: impl AsRef<Path>) -> Result<Option<String>> {
        let path = self.join(relative)?;
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn create_dir_all(&self, relative: impl AsRef<Path>) -> Result<PathBuf> {
        let path = self.join(relative)?;
        fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
        Ok(path)
    }

    pub fn tmp_dir(&self) -> Result<PathBuf> {
        self.create_dir_all(TMP_DIR)
    }

    pub fn exists(&self, relative: impl AsRef<Path>) -> Result<bool> {
        Ok(self.join(relative)?.symlink_metadata().is_ok())
    }

    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<PathBuf> {
        let from = self.join(from)?;
        let to = self.join(to)?;
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::rename(&from, &to)
            .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))?;
        Ok(to)
    }

    pub fn append_line(&self, relative: impl AsRef<Path>, line: &str) -> Result<PathBuf> {
        let path = self.join(relative)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        writeln!(file, "{line}").with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path)
    }

    pub fn remove_tree(&self, relative: impl AsRef<Path>) -> Result<()> {
        let path = self.join(relative)?;
        remove_tree(&path)
    }

    pub fn source_cache(id: &str, tag: Option<&str>) -> PathBuf {
        let base = Path::new("cache").join("sources").join(id);
        match tag {
            Some(tag) => base.join("tags").join(tag),
            None => base.join("head"),
        }
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn make_read_only(path: &Path) -> io::Result<()> {
    set_write_bits(path, false)
}

pub fn make_writable(path: &Path) -> io::Result<()> {
    set_write_bits(path, true)
}

pub fn remove_tree(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("cannot access {}", path.display())),
    }
    make_writable(path)
        .with_context(|| format!("cannot restore write access in {}", path.display()))?;
    let metadata = path.symlink_metadata()?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("cannot remove {}", path.display()))
}

fn set_write_bits(path: &Path, writable: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    let mode = metadata.permissions().mode();
    let wanted = if writable {
        mode | if metadata.is_dir() { 0o700 } else { 0o200 }
    } else {
        mode & !0o222
    };
    let apply = || {
        if wanted != mode {
            fs::set_permissions(path, fs::Permissions::from_mode(wanted))
        } else {
            Ok(())
        }
    };
    if !metadata.is_dir() {
        return apply();
    }
    if writable {
        apply()?;
    }
    for entry in fs::read_dir(path)? {
        set_write_bits(&entry?.path(), writable)?;
    }
    if !writable {
        apply()?;
    }
    Ok(())
}
