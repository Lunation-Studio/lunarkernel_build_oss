// SPDX-License-Identifier: Apache-2.0
//! The lunars that `lunar tool install` installed into a project, at
//! `<root>/.lunar/tool/<commit>/bin/lunar`, and the check that lets a
//! lunar hand a command over to one: the record of lunar's user names that
//! project, build repository, commit and path; `.lunar` belongs to lunar's
//! user and others may not write it (its group may: other commands make it
//! with the user's umask), every directory from `.lunar/tool` down and the file belong to
//! lunar's user and nobody else may write them, and the SHA-256 of the open
//! file is the recorded one. The open file is what runs
//! (`/proc/self/fd/<fd>`), so no path is looked up again between the check
//! and the start.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::pin;
use super::registry::{Record, Registry};
use crate::plugin::tree;
use crate::source::content::hex;

/// The directory of the installed lunars below the project root. It does
/// not follow LUNAR_HOME: the hand-over looks in this one place only.
pub const DIR: &str = ".lunar/tool";
/// The most of a binary that lunar reads: a release build of lunar is
/// tens of megabytes, a debug build some hundreds.
pub const BINARY_LIMIT: u64 = 1 << 30;

/// `<root>/.lunar/tool/<commit>/bin/lunar` below `root`, relative.
pub fn relative_binary(commit: &str) -> PathBuf {
    Path::new(DIR).join(commit).join("bin/lunar")
}

/// The SHA-256 of what `file` reads from its current offset, lowercase
/// hex; at most [`BINARY_LIMIT`] bytes.
pub fn sha256_of(mut file: &File) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > BINARY_LIMIT {
            return Err(std::io::Error::other(format!(
                "larger than {BINARY_LIMIT} bytes"
            )));
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Opens the binary of `record` in the project `root` (canonical) and
/// checks it; why not otherwise.
pub fn open_verified(root: &Path, record: &Record) -> Result<File, String> {
    let relative = relative_binary(&record.commit);
    let expected = root.join(&relative);
    if Path::new(&record.binary) != expected {
        return Err(format!(
            "the record names {} rather than {}",
            record.binary,
            expected.display()
        ));
    }
    let root_dir = File::open(root).map_err(|err| format!("{}: {err}", root.display()))?;
    let lunar = tree::open_child(&root_dir, OsStr::new(".lunar"), true)
        .map_err(|err| format!(".lunar: {err}"))?;
    if let Some(why) = tree::not_own_or_group(&lunar).map_err(|err| format!(".lunar: {err}"))? {
        return Err(format!(".lunar: {why}"));
    }
    let below = relative
        .strip_prefix(".lunar")
        .map_err(|_| format!("{} is not below .lunar", relative.display()))?;
    let file = tree::open_own_below(&lunar, below).map_err(|err| format!(".lunar/{err}"))?;
    let digest = sha256_of(&file).map_err(|err| format!("cannot read it: {err}"))?;
    if digest != record.sha256 {
        return Err(format!(
            "its SHA-256 is {digest}, `lunar tool install` recorded {}",
            record.sha256
        ));
    }
    Ok(file)
}

/// What looking for the pinned lunar found.
#[derive(Debug)]
pub enum Found {
    /// The checked binary, open.
    Verified(File),
    /// No record of lunar's user names this project and commit.
    NotInstalled,
}

/// Why lunar did not hand over.
#[derive(Debug)]
pub enum Refused {
    /// The record of installed lunars cannot be trusted or read: lunar
    /// warns and goes on as if nothing were installed.
    Record(String),
    /// A record names the project and commit, but its binary does not pass
    /// the check.
    Binary(String),
}

/// Looks for the lunar at `commit` installed into the project `root`
/// (canonical) from the build repository `url` (normalized) and checks it,
/// holding the record's lock shared meanwhile.
pub fn find(root: &Path, url: &str, commit: &str) -> Result<Found, Refused> {
    let registry = match Registry::shared(root) {
        Ok(Some(registry)) => registry,
        Ok(None) => return Ok(Found::NotInstalled),
        Err(err) => return Err(Refused::Record(format!("{err:#}"))),
    };
    let records = registry
        .records()
        .map_err(|err| Refused::Record(format!("{err:#}")))?;
    let project = root.to_string_lossy();
    let Some(record) = records
        .iter()
        .find(|r| r.project == project && r.commit == commit && r.url == url)
    else {
        return Ok(Found::NotInstalled);
    };
    open_verified(root, record)
        .map(Found::Verified)
        .map_err(Refused::Binary)
}

/// One lunar below `.lunar/tool` or in the record, for `lunar tool list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub commit: String,
    pub binary: String,
    /// The build repository of the record (normalized), `None` without
    /// one.
    pub url: Option<String>,
    /// lunar.lock pins this commit.
    pub pinned: bool,
    /// The record of lunar's user has this project and commit.
    pub recorded: bool,
    /// The binary passes the hand-over's check.
    pub verified: bool,
    /// Why it does not.
    pub problem: Option<String>,
}

/// The lunars installed into the project `root` (canonical): each
/// `.lunar/tool/<commit>/bin/lunar` and each record of the project, by
/// commit. `record_problem` is why the record could not be read, if so.
pub fn list(root: &Path) -> (Vec<Listed>, Option<String>) {
    let mut commits = std::collections::BTreeSet::new();
    if let Ok(entries) = fs::read_dir(root.join(DIR)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if pin::is_commit(&name)
                && fs::symlink_metadata(root.join(relative_binary(&name))).is_ok()
            {
                commits.insert(name);
            }
        }
    }
    let project = root.to_string_lossy();
    let (records, record_problem) = match Registry::shared(root) {
        Ok(Some(registry)) => match registry.records() {
            Ok(records) => (records, None),
            Err(err) => (Vec::new(), Some(format!("{err:#}"))),
        },
        Ok(None) => (Vec::new(), None),
        Err(err) => (Vec::new(), Some(format!("{err:#}"))),
    };
    let records: Vec<&Record> = records.iter().filter(|r| r.project == project).collect();
    commits.extend(records.iter().map(|r| r.commit.clone()));
    let pinned = pin::read_lock(root).ok().flatten().map(|p| p.commit);
    let listed = commits
        .into_iter()
        .map(|commit| {
            let record = records.iter().find(|r| r.commit == commit);
            let checked = match record {
                Some(record) => open_verified(root, record).map(drop),
                None => Err(
                    "no record: `lunar tool install` did not install it for lunar's user"
                        .to_string(),
                ),
            };
            Listed {
                binary: root.join(relative_binary(&commit)).display().to_string(),
                url: record.map(|r| r.url.clone()),
                pinned: pinned.as_deref() == Some(commit.as_str()),
                recorded: record.is_some(),
                verified: checked.is_ok(),
                problem: checked.err(),
                commit,
            }
        })
        .collect();
    (listed, record_problem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, chown, symlink};

    const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";
    /// A user that is not lunar's (`nobody`); changing an owner needs root.
    const OTHER: u32 = 65534;

    /// A project with lunar at `A` installed as `lunar tool install` lays it
    /// out, and its record.
    fn installed(name: &str) -> (PathBuf, Record) {
        let dir =
            std::env::temp_dir().join(format!("lunar-installed-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join(".lunar/tool").join(A).join("bin");
        fs::create_dir_all(&bin).unwrap();
        for path in [
            dir.join(".lunar/tool"),
            dir.join(".lunar/tool").join(A),
            bin.clone(),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(dir.join(".lunar"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(bin.join("lunar"), b"lunar binary").unwrap();
        fs::set_permissions(bin.join("lunar"), fs::Permissions::from_mode(0o755)).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let record = Record {
            project: root.display().to_string(),
            commit: A.to_string(),
            binary: root.join(relative_binary(A)).display().to_string(),
            sha256: hex(&Sha256::digest(b"lunar binary")),
            url: "github.com/lunation-studio/lunarkernel_build_oss".to_string(),
        };
        (root, record)
    }

    fn refused(root: &Path, record: &Record, what: &str, expect: &str) {
        let err = open_verified(root, record).expect_err(what);
        assert!(err.contains(expect), "{what}: {err}");
    }

    #[test]
    fn the_installed_binary_passes_and_a_group_writable_lunar_directory_is_allowed() {
        let (root, record) = installed("ok");
        assert!(open_verified(&root, &record).is_ok());
        // `.lunar` as other commands make it with umask 0002.
        fs::set_permissions(root.join(".lunar"), fs::Permissions::from_mode(0o775)).unwrap();
        assert!(open_verified(&root, &record).is_ok());
        // Others may not write it.
        fs::set_permissions(root.join(".lunar"), fs::Permissions::from_mode(0o777)).unwrap();
        refused(&root, &record, ".lunar 0777", ".lunar: others may write it");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_binary_or_directory_that_others_may_write_is_refused() {
        let (root, record) = installed("writable");
        let bin = root.join(".lunar/tool").join(A).join("bin");
        for (path, mode, restore) in [
            (bin.join("lunar"), 0o775, 0o755),
            (bin.clone(), 0o770, 0o700),
            (root.join(".lunar/tool").join(A), 0o707, 0o700),
            (root.join(".lunar/tool"), 0o720, 0o700),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            refused(&root, &record, &path.display().to_string(), "may write it");
            fs::set_permissions(&path, fs::Permissions::from_mode(restore)).unwrap();
        }
        assert!(open_verified(&root, &record).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_anywhere_from_lunar_down_is_refused() {
        let (root, record) = installed("link");
        let (other, _) = installed("link-target");
        let bin = root.join(".lunar/tool").join(A).join("bin");
        // The same bytes, so that only the link stops it.
        let target = other.join(relative_binary(A));
        fs::rename(bin.join("lunar"), bin.join("real")).unwrap();
        symlink(&target, bin.join("lunar")).unwrap();
        refused(&root, &record, "bin/lunar", "bin/lunar");
        fs::remove_file(bin.join("lunar")).unwrap();
        fs::rename(bin.join("real"), bin.join("lunar")).unwrap();
        for dir in [".lunar", ".lunar/tool"] {
            let path = root.join(dir);
            fs::rename(&path, root.join("moved")).unwrap();
            symlink(other.join(dir), &path).unwrap();
            refused(&root, &record, dir, dir);
            fs::remove_file(&path).unwrap();
            fs::rename(root.join("moved"), &path).unwrap();
        }
        assert!(open_verified(&root, &record).is_ok());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn changed_bytes_or_another_path_are_refused() {
        let (root, record) = installed("bytes");
        let binary = root.join(relative_binary(A));
        fs::write(&binary, b"lunar binarY").unwrap();
        refused(&root, &record, "bytes", "SHA-256");
        fs::write(&binary, b"lunar binary").unwrap();
        let moved = Record {
            binary: root.join(".lunar/other/bin/lunar").display().to_string(),
            ..record.clone()
        };
        refused(&root, &moved, "path", "rather than");
        assert!(open_verified(&root, &record).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_binary_or_directory_of_another_user_is_refused() {
        if tree::euid() != 0 {
            // Only root can give a file away.
            return;
        }
        let (root, record) = installed("owner");
        let bin = root.join(".lunar/tool").join(A).join("bin");
        for path in [
            bin.join("lunar"),
            bin.clone(),
            root.join(".lunar/tool"),
            root.join(".lunar"),
        ] {
            chown(&path, Some(OTHER), None).unwrap();
            refused(
                &root,
                &record,
                &path.display().to_string(),
                "belongs to user 65534",
            );
            chown(&path, Some(0), None).unwrap();
        }
        assert!(open_verified(&root, &record).is_ok());
        let _ = fs::remove_dir_all(&root);
    }
}
