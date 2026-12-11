// SPDX-License-Identifier: Apache-2.0
//! `.lunar/mcp/` below the project root: the whole documents of the calls
//! (`out/`) and the jobs (`jobs/`, see [`crate::job`]).
//!
//! The directory is not trusted: in another project it may have come with
//! the repository. Every directory on the way is opened below the one
//! before it without following a link and must belong to lunar's user
//! (`.lunar` like `.lunar/tool`; `mcp` and below only writable by that
//! user); files are created with `O_EXCL` and read through directory
//! descriptors without following links, with a size limit.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use lunar_core::plugin::tree::{self, Guard};

use crate::sys;

/// Whole documents are kept for a day, at most this many.
const OUT_KEEP: usize = 50;
const OUT_DAYS: u64 = 1;
/// The most bytes of a stored document that `resources/read` returns.
pub(crate) const READ_LIMIT: u64 = 64 << 20;

/// `.lunar/mcp/` of one project.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

/// Whether `name` is a stored document's name:
/// `<tool>-<YYYYMMDDTHHMMSSZ>-<4 hex digits>.json`.
pub(crate) fn is_out_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    let mut parts = stem.rsplitn(3, '-');
    let (Some(hex), Some(stamp), Some(tool)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !tool.is_empty()
        && tool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && is_stamp(stamp)
        && hex.len() == 4
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `YYYYMMDDTHHMMSSZ`.
pub(crate) fn is_stamp(stamp: &str) -> bool {
    let b = stamp.as_bytes();
    b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit)
}

/// The stamp of a stored name, for ordering and age.
fn stamp_of(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    let mut parts = stem.rsplitn(3, '-');
    parts.next()?;
    parts.next()
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `.lunar/mcp`, made when missing, with its `.gitignore`.
    pub(crate) fn mcp_dir(&self) -> io::Result<File> {
        let root = File::open(&self.root)?;
        let lunar = tree::own_child_dir(&root, OsStr::new(".lunar"), 0o755, Guard::Owned)
            .map_err(|err| io::Error::other(format!(".lunar: {err}")))?;
        let mcp = tree::own_child_dir(&lunar, OsStr::new("mcp"), 0o700, Guard::Own)
            .map_err(|err| io::Error::other(format!(".lunar/mcp: {err}")))?;
        // Keeps the files out of git; not a safety measure.
        match tree::create_new_at(&mcp, OsStr::new(".gitignore"), 0o644) {
            Ok(mut file) => file.write_all(b"*\n")?,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        Ok(mcp)
    }

    /// `.lunar/mcp/<name>`, made when missing.
    pub(crate) fn sub_dir(&self, name: &str) -> io::Result<File> {
        let mcp = self.mcp_dir()?;
        tree::own_child_dir(&mcp, OsStr::new(name), 0o700, Guard::Own)
            .map_err(|err| io::Error::other(format!(".lunar/mcp/{name}: {err}")))
    }

    /// The path that names a stored document, for the result.
    pub(crate) fn out_path(&self, name: &str) -> PathBuf {
        self.root.join(".lunar/mcp/out").join(name)
    }

    /// Stores the whole document of a call of `tool`; returns its name.
    /// Drops the documents older than a day, and all but the newest
    /// [`OUT_KEEP`].
    pub(crate) fn save(&self, tool: &str, bytes: &[u8]) -> io::Result<String> {
        let out = self.sub_dir("out")?;
        let stamp = sys::compact_utc(sys::now_secs());
        let mut tries = 0;
        let name = loop {
            let name = format!("{tool}-{stamp}-{}.json", sys::random_hex4());
            match tree::create_new_at(&out, OsStr::new(&name), 0o600) {
                Ok(mut file) => {
                    file.write_all(bytes)?;
                    break name;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists && tries < 8 => tries += 1,
                Err(err) => return Err(err),
            }
        };
        prune(&out, &name, OUT_KEEP, OUT_DAYS, is_out_name, false);
        Ok(name)
    }

    /// A stored document by name ([`is_out_name`]).
    /// Stores `bytes` as `name` (an out name) unless a document of that
    /// name is stored already: the result of a job is stored once. The
    /// document is written under another name first and renamed, so that
    /// `name` never shows a part of it.
    pub(crate) fn save_as(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if !is_out_name(name) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let out = self.sub_dir("out")?;
        if has(&out, name) {
            return Ok(());
        }
        let (part, mut file) = new_part(&out, name)?;
        let written = file.write_all(bytes).and_then(|()| {
            std::fs::rename(tree::child_path(&out, &part), tree::child_path(&out, name))
        });
        if let Err(err) = written {
            // Only the file made above is removed: a name another writer
            // holds is never touched.
            let _ = tree::remove_at(&out, OsStr::new(&part), false);
            return Err(err);
        }
        prune(&out, name, OUT_KEEP, OUT_DAYS, is_out_name, false);
        Ok(())
    }

    pub(crate) fn read_out(&self, name: &str) -> io::Result<Vec<u8>> {
        if !is_out_name(name) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let out = self.sub_dir("out")?;
        read_in(&out, name, READ_LIMIT)
    }
}

/// Makes a new hidden file for `name` in `out`, trying another name when one
/// is taken.
fn new_part(out: &File, name: &str) -> io::Result<(String, File)> {
    const TRIES: usize = 8;
    let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
    for _ in 0..TRIES {
        let part = format!(".{name}.{}", sys::random_hex4());
        match tree::create_new_at(out, OsStr::new(&part), 0o600) {
            Ok(file) => return Ok((part, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last = err,
            Err(err) => return Err(err),
        }
    }
    Err(last)
}

/// Reads the file `name` of the store directory `dir`, at most `limit`
/// bytes. It must be a regular file of lunar's user with one name: never a
/// link, a FIFO or a device, and never a hard link to a file elsewhere.
pub(crate) fn read_in(dir: &File, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = open_own(dir, name)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(format!("larger than {limit} bytes")));
    }
    Ok(bytes)
}

/// Opens the file `name` of `dir` for reading under the rules of
/// [`read_in`]. The type is looked at before the file is opened, and the
/// open does not wait, so a FIFO swapped in between never blocks; the
/// opened file is checked again.
pub(crate) fn open_own(dir: &File, name: &str) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = tree::child_path(dir, name);
    if !std::fs::symlink_metadata(&path)?.is_file() {
        return Err(io::Error::other(format!("{name}: not a regular file")));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(tree::no_follow() | sys::O_NONBLOCK)
        .open(&path)?;
    check_own(&file, name)?;
    Ok(file)
}

/// Requires `file` to be a regular file of lunar's user with one name.
pub(crate) fn check_own(file: &File, name: &str) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{name}: not a regular file")));
    }
    if meta.nlink() != 1 {
        return Err(io::Error::other(format!(
            "{name}: has other names (hard links)"
        )));
    }
    if meta.uid() != tree::euid() {
        return Err(io::Error::other(format!(
            "{name}: belongs to user {}, not to lunar's user",
            meta.uid()
        )));
    }
    Ok(())
}

/// Whether `dir` has a regular file `name` (a link, of any target, does
/// not count); nothing is opened.
pub(crate) fn has(dir: &File, name: &str) -> bool {
    std::fs::symlink_metadata(tree::child_path(dir, name)).is_ok_and(|meta| meta.is_file())
}

/// The out name whose hidden part file `name` is (`.<out name>.<hex>`,
/// [`new_part`]).
fn part_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix('.')?;
    let (out, hex) = rest.rsplit_once('.')?;
    (hex.len() == 4
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && is_out_name(out))
    .then_some(out)
}

/// Removes the entries of `dir` that `matches` accepts (files, or with
/// `dirs` directories of files) beyond the newest `keep` or older than
/// `days`, except `current`. Errors leave an entry in place.
pub(crate) fn prune(
    dir: &File,
    current: &str,
    keep: usize,
    days: u64,
    matches: fn(&str) -> bool,
    dirs: bool,
) {
    let Ok(entries) = tree::list_at(dir) else {
        return;
    };
    let entries: Vec<String> = entries
        .into_iter()
        .filter(|(_, is_dir)| *is_dir == dirs)
        .filter_map(|(name, _)| name.into_string().ok())
        .collect();
    let cutoff = sys::compact_utc(sys::now_secs().saturating_sub(days * 86_400));
    if !dirs {
        // A part file that a writer killed halfway left behind: removed
        // once it is as old as the documents that go.
        for name in &entries {
            if let Some(out) = part_of(name)
                && stamp_of(out).is_some_and(|stamp| stamp < cutoff.as_str())
            {
                let _ = tree::remove_at(dir, OsStr::new(name), false);
            }
        }
    }
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|name| matches(name) && name != current)
        .collect();
    let key = |name: &String| {
        if dirs {
            name.get(..16).unwrap_or("").to_string()
        } else {
            stamp_of(name).unwrap_or("").to_string()
        }
    };
    names.sort_by_key(|name| std::cmp::Reverse(key(name)));
    for (index, name) in names.iter().enumerate() {
        // The current entry is one of the kept ones.
        if index + 1 < keep && key(name) >= cutoff {
            continue;
        }
        if dirs {
            remove_dir(dir, name);
        } else {
            let _ = tree::remove_at(dir, OsStr::new(name), false);
        }
    }
}

/// Removes the directory `name` below `dir` and the files in it; a
/// directory inside is left, and so is the directory then.
pub(crate) fn remove_dir(dir: &File, name: &str) {
    // Only a directory of lunar's user alone, like the ones it reads.
    let Ok(child) = tree::open_child(dir, OsStr::new(name), true) else {
        return;
    };
    if !matches!(tree::not_own(&child), Ok(None)) {
        return;
    }
    if let Ok(entries) = tree::list_at(&child) {
        for (entry, is_dir) in entries {
            if !is_dir {
                let _ = tree::remove_at(&child, &entry, false);
            }
        }
    }
    let _ = tree::remove_at(dir, OsStr::new(name), true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunar-mcp-store-{name}-{}-{}",
            std::process::id(),
            sys::random_hex4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names() {
        assert!(is_out_name("plan-20261207T010203Z-0a1f.json"));
        assert!(is_out_name("feature_check-20261207T010203Z-0a1f.json"));
        assert!(is_out_name("plugin_bench-2-20261207T010203Z-0a1f.json"));
        assert_eq!(
            part_of(".plan-20261207T010203Z-0a1f.json.00ff"),
            Some("plan-20261207T010203Z-0a1f.json")
        );
        assert_eq!(part_of("plan-20261207T010203Z-0a1f.json.00ff"), None);
        assert_eq!(part_of(".plan-20261207T010203Z-0a1f.json.00FF"), None);
        for bad in [
            "plan-20261207T010203Z-0A1F.json",
            "plan-20261207T010203Z-0a1.json",
            "../plan-20261207T010203Z-0a1f.json",
            "plan-2026120T010203Z-0a1f.json",
            "plan-20261207T010203Z-0a1f.json.x",
            "-20261207T010203Z-0a1f.json",
            "Plan-20261207T010203Z-0a1f.json",
        ] {
            assert!(!is_out_name(bad), "{bad}");
        }
    }

    #[test]
    fn save_read_and_prune() {
        let root = tmp("save");
        let store = Store::new(&root);
        let name = store.save("plan", b"{\"schema_version\":1}").unwrap();
        assert_eq!(store.read_out(&name).unwrap(), b"{\"schema_version\":1}");
        assert_eq!(
            std::fs::read_to_string(root.join(".lunar/mcp/.gitignore")).unwrap(),
            "*\n"
        );
        // An old document goes, a fresh one stays.
        let out = root.join(".lunar/mcp/out");
        std::fs::write(out.join("plan-20000101T000000Z-0000.json"), "{}").unwrap();
        // So does a part file that a killed writer left, by its age.
        let old_part = format!(".plan-20000101T000000Z-0000.json.{}", sys::random_hex4());
        let fresh_part = format!(".{name}.{}", sys::random_hex4());
        std::fs::write(out.join(&old_part), "{").unwrap();
        std::fs::write(out.join(&fresh_part), "{").unwrap();
        let second = store.save("plan", b"{}").unwrap();
        assert!(!out.join("plan-20000101T000000Z-0000.json").exists());
        assert!(!out.join(&old_part).exists());
        assert!(out.join(&fresh_part).exists());
        assert!(out.join(&name).exists() && out.join(&second).exists());
        assert!(store.read_out("../../lunar.toml").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn links_are_refused() {
        let root = tmp("link");
        let elsewhere = tmp("elsewhere");
        std::fs::create_dir_all(root.join(".lunar")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(".lunar/mcp")).unwrap();
        let store = Store::new(&root);
        assert!(store.save("plan", b"{}").is_err());
        std::fs::remove_dir_all(root.join(".lunar/mcp")).unwrap();
        // A link in out/ with a valid name is not read.
        let name = store.save("plan", b"{}").unwrap();
        let out = root.join(".lunar/mcp/out");
        std::fs::write(elsewhere.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(
            elsewhere.join("secret"),
            out.join("plan-20991231T000000Z-beef.json"),
        )
        .unwrap();
        assert!(store.read_out("plan-20991231T000000Z-beef.json").is_err());
        // Nor a hard link to a file elsewhere, nor a FIFO.
        std::fs::hard_link(
            elsewhere.join("secret"),
            out.join("plan-20991231T000000Z-cafe.json"),
        )
        .unwrap();
        assert!(store.read_out("plan-20991231T000000Z-cafe.json").is_err());
        let fifo = out.join("plan-20991231T000000Z-f1f0.json");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(store.read_out("plan-20991231T000000Z-f1f0.json").is_err());
        assert!(store.read_out(&name).is_ok());
        // A link planted at the name of a job's document does not count
        // as the stored document: the document takes its place.
        let planted = "check-20991231T000000Z-0b0b.json";
        std::os::unix::fs::symlink(elsewhere.join("secret"), out.join(planted)).unwrap();
        store.save_as(planted, b"{\"schema_version\":1}").unwrap();
        assert_eq!(store.read_out(planted).unwrap(), b"{\"schema_version\":1}");
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("secret")).unwrap(),
            "x"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&elsewhere).unwrap();
    }
}
