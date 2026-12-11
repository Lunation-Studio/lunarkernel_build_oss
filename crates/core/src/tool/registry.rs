// SPDX-License-Identifier: Apache-2.0
//! The record of the lunars that `lunar tool install` installed:
//! `$XDG_DATA_HOME/lunar/installed.toml` (`~/.local/share/lunar/` without
//! `XDG_DATA_HOME`), with its lock file `installed.toml.lock` the only files
//! lunar keeps outside a project, so that nothing in a project can add to
//! them.
//!
//! ```toml
//! schema = 1
//! installs = [
//!   { binary = "<root>/.lunar/tool/<commit>/bin/lunar", commit = "<commit>", project = "<root>", sha256 = "<hex>", url = "<normalized url>" },
//! ]
//! ```
//!
//! The directory and its files must belong to lunar's user and be
//! writable by nobody else, and the directory may not be inside the
//! project. `installed.toml.lock` serializes the writers (an install holds
//! it while it replaces the binary and writes the record, so the two
//! always match) against the readers (the hand-over holds it shared while
//! it checks the binary).

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::plugin::tree;

/// The record file.
pub const FILE: &str = "installed.toml";
const LOCK_FILE: &str = "installed.toml.lock";
const SCHEMA: u32 = 1;
/// The most of the record file that lunar reads.
const LIMIT: u64 = 4 << 20;

/// One installed lunar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The project root, canonical.
    pub project: String,
    pub commit: String,
    /// `<project>/.lunar/tool/<commit>/bin/lunar`.
    pub binary: String,
    /// The SHA-256 of the binary, lowercase hex.
    pub sha256: String,
    /// The build repository it was built from, normalized
    /// ([`crate::config::trust::normalize`]): the hand-over runs it only
    /// for a lock that pins the same repository.
    pub url: String,
}

#[derive(Serialize, Deserialize)]
struct Document {
    schema: u32,
    #[serde(default)]
    installs: Vec<Record>,
}

/// The directory of the record: `$XDG_DATA_HOME/lunar`, else
/// `$HOME/.local/share/lunar` (a relative or empty `XDG_DATA_HOME` is
/// ignored, as the XDG base directory specification says).
pub fn dir() -> Result<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if let Some(data) = absolute("XDG_DATA_HOME") {
        return Ok(data.join("lunar"));
    }
    match absolute("HOME") {
        Some(home) => Ok(home.join(".local/share/lunar")),
        None => bail!(
            "neither XDG_DATA_HOME nor HOME is an absolute path, so lunar has no place for {FILE}"
        ),
    }
}

/// `path` with its longest existing ancestor resolved: where it is or
/// would be made.
pub(crate) fn resolved(path: &Path) -> io::Result<PathBuf> {
    crate::infra::user_dir::resolved(path)
}

/// Refuses a record directory inside the project root `project`: the
/// project's contents would then decide what lunar runs.
fn outside(dir: &Path, project: &Path) -> Result<()> {
    let real = resolved(dir).with_context(|| format!("cannot resolve {}", dir.display()))?;
    let project = fs::canonicalize(project)
        .with_context(|| format!("cannot resolve {}", project.display()))?;
    if real.starts_with(&project) {
        bail!(
            "{} is inside the project {}; lunar keeps the record of installed lunars outside any project (set XDG_DATA_HOME elsewhere)",
            real.display(),
            project.display()
        );
    }
    Ok(())
}

/// Checks, before an install fetches and builds anything, that its record
/// can be written: the record directory has a place outside the project
/// `project`, and where it exists, it, its lock file and its record file
/// belong to lunar's user, nobody else may write them, and the record file
/// is one this lunar reads. Takes no lock: the record file is only ever
/// replaced whole.
pub fn preflight(project: &Path) -> Result<()> {
    preflight_in(&dir()?, project)
}

fn preflight_in(dir: &Path, project: &Path) -> Result<()> {
    outside(dir, project)?;
    if fs::symlink_metadata(dir).is_ok()
        && let Some(registry) = Registry::open(dir.to_path_buf(), false)?
    {
        registry.records()?;
    }
    Ok(())
}

/// The record directory, open, with its lock held.
pub struct Registry {
    dir: PathBuf,
    handle: File,
    /// Held until dropped.
    _lock: File,
}

fn checked(file: &File, what: &Path) -> Result<()> {
    if let Some(why) =
        tree::not_own(file).with_context(|| format!("cannot inspect {}", what.display()))?
    {
        bail!("{}: {why}", what.display());
    }
    Ok(())
}

impl Registry {
    /// Opens the record directory of lunar's user for an install, made
    /// (0700) when missing, holding its lock alone.
    pub fn exclusive(project: &Path) -> Result<Self> {
        let dir = dir()?;
        outside(&dir, project)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let registry = Self::open(dir, true)?.context("the record directory vanished")?;
        registry
            ._lock
            .lock()
            .context("cannot lock the record of installed lunars")?;
        Ok(registry)
    }

    /// Opens the record directory to read it, holding its lock shared;
    /// `None` when no install ever made it.
    pub fn shared(project: &Path) -> Result<Option<Self>> {
        let dir = dir()?;
        if fs::symlink_metadata(&dir).is_err() {
            return Ok(None);
        }
        outside(&dir, project)?;
        let Some(registry) = Self::open(dir, false)? else {
            return Ok(None);
        };
        registry
            ._lock
            .lock_shared()
            .context("cannot lock the record of installed lunars")?;
        Ok(Some(registry))
    }

    /// The directory and its lock file, both checked; `None` when `create`
    /// is not set and either is missing.
    fn open(dir: PathBuf, create: bool) -> Result<Option<Self>> {
        let handle = match tree::open_dir(&dir) {
            Ok(handle) => handle,
            Err(err) if !create && err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(anyhow!(err).context(format!(
                    "cannot open {} (lunar does not follow a link there)",
                    dir.display()
                )));
            }
        };
        checked(&handle, &dir)?;
        let lock_path = tree::child_path(&handle, LOCK_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(create)
            .create(create)
            .mode(0o600)
            .custom_flags(tree::no_follow())
            .open(&lock_path);
        let lock = match lock {
            Ok(lock) => lock,
            Err(err) if !create && err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(
                    anyhow!(err).context(format!("cannot open {}", dir.join(LOCK_FILE).display()))
                );
            }
        };
        if !lock.metadata()?.is_file() {
            bail!("{} is not a regular file", dir.join(LOCK_FILE).display());
        }
        checked(&lock, &dir.join(LOCK_FILE))?;
        Ok(Some(Self {
            dir,
            handle,
            _lock: lock,
        }))
    }

    /// The record file's path.
    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    /// The records; none when the file is missing.
    pub fn records(&self) -> Result<Vec<Record>> {
        let file = match tree::open_child(&self.handle, OsStr::new(FILE), false) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(anyhow!(err).context(format!(
                    "cannot open {} (lunar does not follow a link there)",
                    self.path().display()
                )));
            }
        };
        if !file.metadata()?.is_file() {
            bail!("{} is not a regular file", self.path().display());
        }
        checked(&file, &self.path())?;
        let mut text = String::new();
        file.take(LIMIT + 1)
            .read_to_string(&mut text)
            .with_context(|| format!("cannot read {}", self.path().display()))?;
        if text.len() as u64 > LIMIT {
            bail!("{} is larger than {LIMIT} bytes", self.path().display());
        }
        parse(&text).with_context(|| format!("{} is not lunar's record", self.path().display()))
    }

    /// Replaces the record file with `records`.
    pub fn save(&self, records: &[Record]) -> Result<()> {
        let text = render(records)?;
        let name = format!(".{FILE}.{}", std::process::id());
        let staging = tree::child_path(&self.handle, &name);
        let _ = fs::remove_file(&staging);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
            .with_context(|| format!("cannot create {}", self.dir.join(&name).display()))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("cannot write {}", self.dir.join(&name).display()))?;
        drop(file);
        fs::rename(&staging, tree::child_path(&self.handle, FILE))
            .with_context(|| format!("cannot replace {}", self.path().display()))
    }
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn absolute_plain(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

fn parse(text: &str) -> Result<Vec<Record>> {
    let document: Document =
        toml::from_str(text).map_err(|err| anyhow!("{}", err.to_string().trim_end()))?;
    if document.schema != SCHEMA {
        bail!(
            "unsupported schema {} (this lunar reads schema {SCHEMA})",
            document.schema
        );
    }
    for record in &document.installs {
        if !absolute_plain(&record.project)
            || !absolute_plain(&record.binary)
            || !is_hex(&record.commit, 40)
            || !is_hex(&record.sha256, 64)
            || record.url.is_empty()
            || !record.url.bytes().all(|b| b.is_ascii_graphic())
        {
            bail!("invalid record {record:?}");
        }
    }
    Ok(document.installs)
}

fn render(records: &[Record]) -> Result<String> {
    let mut installs = records.to_vec();
    installs.sort_by(|a, b| (&a.project, &a.commit).cmp(&(&b.project, &b.commit)));
    let body = toml::to_string(&Document {
        schema: SCHEMA,
        installs,
    })
    .context("cannot serialize the record of installed lunars")?;
    lunar_style::fix(&body).context("cannot lay out the record of installed lunars")
}

/// `records` with `record` in place of the one of the same project and
/// commit, and without the records whose binary is gone.
pub fn upsert(records: Vec<Record>, record: Record) -> Vec<Record> {
    let mut out: Vec<Record> = records
        .into_iter()
        .filter(|r| !(r.project == record.project && r.commit == record.commit))
        .filter(|r| fs::symlink_metadata(&r.binary).is_ok())
        .collect();
    out.push(record);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";

    const URL: &str = "github.com/lunation-studio/lunarkernel_build_oss";

    fn record(project: &str, binary: &str) -> Record {
        Record {
            project: project.to_string(),
            commit: A.to_string(),
            binary: binary.to_string(),
            sha256: "0".repeat(64),
            url: URL.to_string(),
        }
    }

    #[test]
    fn the_record_round_trips_as_an_inline_array() {
        let text = render(&[record("/p", "/p/.lunar/tool/x/bin/lunar")]).unwrap();
        assert!(text.starts_with("schema = 1\n"), "{text}");
        assert!(text.contains("installs = ["), "{text}");
        assert!(!text.contains("[[installs]]"), "{text}");
        assert_eq!(
            parse(&text).unwrap(),
            [record("/p", "/p/.lunar/tool/x/bin/lunar")]
        );
        for bad in [
            "schema = 2\n".to_string(),
            text.replace(A, "abc"),
            text.replace("\"/p\"", "\"p\""),
            text.replace("\"/p/.lunar", "\"/p/../.lunar"),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn upsert_replaces_the_same_install_and_drops_gone_binaries() {
        let dir = std::env::temp_dir().join(format!("lunar-registry-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("kept");
        fs::write(&kept, "x").unwrap();
        let kept = kept.to_str().unwrap();
        let other = Record {
            commit: "1".repeat(40),
            ..record("/p", kept)
        };
        let records = vec![
            record("/p", kept),
            other.clone(),
            record("/q", "/gone/lunar"),
        ];
        let new = Record {
            sha256: "1".repeat(64),
            ..record("/p", kept)
        };
        assert_eq!(upsert(records, new.clone()), [other, new]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A record directory as an install leaves it: 0700, with the lock
    /// file and the record file (0600).
    fn written(name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("lunar-record-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let registry = Registry::open(dir.clone(), true).unwrap().unwrap();
        registry
            .save(&[record("/p", "/p/.lunar/tool/x/bin/lunar")])
            .unwrap();
        dir
    }

    /// Why opening and reading the record directory `dir` fails.
    fn read_error(dir: &Path) -> String {
        match Registry::open(dir.to_path_buf(), false) {
            Err(err) => format!("{err:#}"),
            Ok(None) => "missing".to_string(),
            Ok(Some(registry)) => match registry.records() {
                Err(err) => format!("{err:#}"),
                Ok(_) => panic!("{} was read", dir.display()),
            },
        }
    }

    #[test]
    fn a_record_file_lock_or_directory_that_others_may_write_or_a_link_is_refused() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = written("guards");
        let registry = Registry::open(dir.clone(), false).unwrap().unwrap();
        assert_eq!(registry.records().unwrap().len(), 1);
        drop(registry);
        for (name, mode, restore) in [
            (FILE, 0o620, 0o600),
            (LOCK_FILE, 0o606, 0o600),
            ("", 0o770, 0o700),
        ] {
            let path = dir.join(name);
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let err = read_error(&dir);
            assert!(err.contains("may write it"), "{name}: {err}");
            fs::set_permissions(&path, fs::Permissions::from_mode(restore)).unwrap();
        }
        let other = written("guards-other");
        for name in [FILE, LOCK_FILE] {
            let path = dir.join(name);
            fs::rename(&path, dir.join("moved")).unwrap();
            symlink(other.join(name), &path).unwrap();
            let err = read_error(&dir);
            assert!(err.contains(name), "{name}: {err}");
            fs::remove_file(&path).unwrap();
            fs::rename(dir.join("moved"), &path).unwrap();
        }
        let linked = dir.with_extension("link");
        let _ = fs::remove_file(&linked);
        symlink(&other, &linked).unwrap();
        assert!(read_error(&linked).contains("does not follow a link"));
        assert!(
            Registry::open(dir.clone(), false)
                .unwrap()
                .unwrap()
                .records()
                .is_ok()
        );
        for path in [&dir, &other] {
            let _ = fs::remove_dir_all(path);
        }
        let _ = fs::remove_file(&linked);
    }

    #[test]
    fn a_record_file_lock_or_directory_of_another_user_is_refused() {
        use std::os::unix::fs::chown;
        if tree::euid() != 0 {
            // Only root can give a file away.
            return;
        }
        let dir = written("owner");
        for name in [FILE, LOCK_FILE, ""] {
            let path = dir.join(name);
            chown(&path, Some(65534), None).unwrap();
            let err = read_error(&dir);
            assert!(err.contains("belongs to user 65534"), "{name:?}: {err}");
            chown(&path, Some(0), None).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_reads_the_record_file_before_an_install_builds_anything() {
        let project = std::env::temp_dir().join(format!(
            "lunar-record-preflight-project-{}",
            std::process::id()
        ));
        fs::create_dir_all(&project).unwrap();
        let dir = written("preflight");
        preflight_in(&dir, &project).unwrap();
        fs::write(dir.join(FILE), "schema = 9\n").unwrap();
        let err = format!("{:#}", preflight_in(&dir, &project).unwrap_err());
        assert!(err.contains("unsupported schema 9"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
        preflight_in(&dir, &project).unwrap();
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn a_record_directory_inside_the_project_is_refused() {
        let dir = std::env::temp_dir().join(format!("lunar-registry-in-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(outside(&dir.join("data/lunar"), &dir).is_err());
        assert!(outside(&dir, &dir).is_err());
        assert!(outside(Path::new("/nonexistent-lunar-data/lunar"), &dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
