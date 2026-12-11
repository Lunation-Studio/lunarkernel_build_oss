use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::is_relative_path;
use crate::infra::error::{ErrorExt as _, ResultExt as _};
use crate::infra::progress;
use crate::source::content;

use super::repo::{Repo, Scratch};
use super::{SCHEMA_VERSION, details};

pub(super) const STATE: &str = "lunar-dev.json";
pub(super) const PENDING: &str = "lunar-dev.json.new";
/// The contents that an export replaced or deleted, named by their sha256,
/// until the export is finished or undone.
pub(super) const BACKUP: &str = "lunar-dev.backup";
pub(super) const PROTECTED: &str = "protected-exports";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct State {
    pub(super) schema_version: u32,
    pub(super) profile: String,
    pub(super) source: String,
    pub(super) branch: String,
    pub(super) kernel_dir: String,
    pub(super) tag: String,
    pub(super) base: String,
    pub(super) vendor_dir: PathBuf,
    /// The repository with features of the session (`--vendor`), whose
    /// working tree `vendor_dir` is; lunar's when left out.
    #[serde(default = "lunar_vendor", skip_serializing_if = "is_lunar")]
    pub(super) vendor: String,
    pub(super) project_root: PathBuf,
    pub(super) lunar_version: String,
    pub(super) owners: Vec<String>,
    pub(super) selected: Vec<String>,
    pub(super) entries: Vec<Entry>,
    pub(super) items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) origin: String,
    pub(super) path: String,
    pub(super) sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) list_key: Option<String>,
}

impl Entry {
    pub(super) fn file(&self) -> FileKey {
        FileKey {
            project: self.origin == "profile",
            path: self.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Item {
    pub(super) commit: String,
    #[serde(flatten)]
    pub(super) kind: ItemKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum ItemKind {
    Patch { entry: usize },
    Base { base: Base },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Base {
    pub(super) id: String,
    #[serde(flatten)]
    pub(super) contents: BaseContents,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum BaseContents {
    Run { entries: Vec<usize> },
    Delete { deleted: Vec<String> },
}

impl State {
    pub(super) fn load(repo: &Repo, project: &Path, profile: &str) -> Result<Self> {
        let path = repo.git_dir().join(STATE);
        (|| -> Result<Self> {
            let state: Self = serde_json::from_reader(File::open(&path)?)?;
            state.validate(project, profile)?;
            Ok(state)
        })()
        .with_context(|| format!("cannot load {}", path.display()))
        .coded(details("dev.history", profile))
    }

    fn validate(&self, project: &Path, profile: &str) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported dev state version {}",
            self.schema_version
        );
        ensure!(
            self.profile == profile && self.project_root == project,
            "dev state belongs to another project or profile"
        );
        ensure!(
            self.kernel_dir == "."
                && self.vendor_dir.is_absolute()
                && self.vendor_dir.to_str().is_some(),
            "invalid dev repository paths"
        );
        ensure!(
            valid_oid(&self.base)
                && self
                    .selected
                    .iter()
                    .all(|owner| self.owners.contains(owner)),
            "invalid dev base or selected owner"
        );
        let mut paths = BTreeSet::new();
        for entry in &self.entries {
            ensure!(
                valid_path(&entry.path) && paths.insert(&entry.path),
                "invalid or duplicate patch path {:?}",
                entry.path
            );
            ensure!(
                self.owners.contains(&entry.origin),
                "unknown patch owner {:?}",
                entry.origin
            );
        }
        let mut bases = BTreeSet::new();
        for item in &self.items {
            ensure!(valid_oid(&item.commit), "invalid dev commit ID");
            match &item.kind {
                ItemKind::Patch { entry } => {
                    ensure!(*entry < self.entries.len(), "invalid patch index {entry}")
                }
                ItemKind::Base { base } => {
                    ensure!(bases.insert(&base.id), "duplicate base item {}", base.id);
                    match &base.contents {
                        BaseContents::Run { entries } => ensure!(
                            !entries.is_empty()
                                && entries.iter().all(|&entry| entry < self.entries.len()),
                            "invalid base run {}",
                            base.id
                        ),
                        BaseContents::Delete { deleted } => ensure!(
                            base.id == PROTECTED && deleted.iter().all(|path| valid_path(path)),
                            "invalid protected exports"
                        ),
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn create(&self, repo: &Repo) -> Result<()> {
        write_new(&repo.git_dir().join(STATE), self)
    }

    pub(super) fn rank(&self, owner: &str) -> Option<usize> {
        self.owners
            .iter()
            .position(|name| name == owner)
            .map(|index| index + 1)
    }

    pub(super) fn interval(&self, base: &Base) -> (usize, usize) {
        match &base.contents {
            BaseContents::Delete { .. } => (0, 0),
            BaseContents::Run { entries } => {
                let rank =
                    |entry: usize| self.rank(&self.entries[entry].origin).expect("known owner");
                (rank(entries[0]), rank(entries[entries.len() - 1]))
            }
        }
    }
}

pub(super) fn valid_path(path: &str) -> bool {
    is_relative_path(path) && path.trim() == path && !path.contains(['\n', '\r', '\0'])
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn sha(bytes: &[u8]) -> String {
    content::hex(&Sha256::digest(bytes))
}

#[derive(Debug, Clone, Ord, PartialOrd, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileKey {
    pub(super) project: bool,
    pub(super) path: String,
}

impl FileKey {
    pub(super) fn target(&self, state: &State) -> Result<PathBuf> {
        ensure!(
            valid_path(&self.path),
            "invalid dev file path {:?}",
            self.path
        );
        Ok(self.root(state).join(&self.path))
    }

    fn root<'a>(&self, state: &'a State) -> &'a Path {
        if self.project {
            &state.project_root
        } else {
            &state.vendor_dir
        }
    }

    pub(super) fn output(&self, state: &State) -> Result<PathBuf> {
        let target = self.target(state)?;
        let root = self.root(state);
        check_root(root)?;
        for path in target.ancestors().take_while(|path| *path != root) {
            match path.symlink_metadata() {
                Ok(meta) => ensure!(
                    !meta.is_symlink(),
                    "refusing to write through symbolic link {}",
                    path.display()
                ),
                Err(err) if err.kind() == ErrorKind::NotFound => (),
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot inspect {}", path.display()));
                }
            }
        }
        Ok(target)
    }

    pub(super) fn digest(&self, state: &State) -> Result<Option<String>> {
        let path = self.target(state)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(sha(&bytes))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Pending {
    #[serde(flatten)]
    pub(super) state: State,
    pub(super) recovery: Recovery,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Recovery {
    pub(super) branch: String,
    pub(super) old_head: String,
    pub(super) new_head: String,
    pub(super) files: Vec<FileChange>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct FileChange {
    pub(super) file: FileKey,
    pub(super) old: Option<String>,
    pub(super) new: Option<String>,
}

impl Pending {
    pub(super) fn create(&self, repo: &Repo) -> Result<()> {
        let scratch = Scratch::new(&repo.git_dir())?;
        let staged = scratch.join(PENDING);
        write_new(&staged, self)?;
        let target = repo.git_dir().join(PENDING);
        fs::hard_link(staged, &target)
            .with_context(|| format!("cannot create {}", target.display()))
    }

    /// Saves the current contents of every file that the export replaces or
    /// deletes, so that an interrupted export can be undone.
    pub(super) fn backup(&self, repo: &Repo) -> Result<()> {
        let dir = repo.git_dir().join(BACKUP);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        for change in &self.recovery.files {
            let Some(old) = &change.old else {
                continue;
            };
            let target = change.file.target(&self.state)?;
            let bytes =
                fs::read(&target).with_context(|| format!("cannot read {}", target.display()))?;
            ensure!(
                &sha(&bytes) == old,
                "{} changed while preparing the export",
                change.file.path
            );
            write_synced(&dir.join(old), &bytes)?;
        }
        Ok(())
    }

    pub(super) fn finish(&self, repo: &Repo, head: &str) -> Result<()> {
        ensure!(
            repo.branch()?.as_deref() == Some(&self.recovery.branch),
            "HEAD changed branches"
        );
        repo.update(&self.recovery.branch, &self.recovery.new_head, head)?;
        fs::rename(repo.git_dir().join(PENDING), repo.git_dir().join(STATE))
            .context("cannot replace the dev state")?;
        discard_backup(repo);
        Ok(())
    }
}

/// Removes the pending state of an export that wrote nothing, or whose
/// writes were undone.
pub(super) fn discard(repo: &Repo) -> Result<()> {
    let path = repo.git_dir().join(PENDING);
    fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))?;
    discard_backup(repo);
    Ok(())
}

fn discard_backup(repo: &Repo) {
    let dir = repo.git_dir().join(BACKUP);
    if let Err(err) = fs::remove_dir_all(&dir)
        && err.kind() != ErrorKind::NotFound
    {
        progress::warn(&format!("cannot delete {}: {err}", dir.display()));
    }
}

/// Exclusive locks on the vendor and project directories that an export
/// writes, so that exports from two dev trees cannot interleave there.
pub(super) struct RootLocks {
    _files: Vec<File>,
}

impl RootLocks {
    pub(super) fn acquire<'a>(
        state: &State,
        files: impl IntoIterator<Item = &'a FileKey>,
    ) -> Result<Self> {
        let roots = files
            .into_iter()
            .map(|file| file.root(state))
            .collect::<BTreeSet<_>>();
        let mut locks = Vec::new();
        for root in roots {
            check_root(root)?;
            let file =
                File::open(root).with_context(|| format!("cannot open {}", root.display()))?;
            match file.try_lock() {
                Ok(()) => locks.push(file),
                Err(TryLockError::WouldBlock) => {
                    return Err(anyhow!(
                        "another lunar dev export is writing to {}",
                        root.display()
                    )
                    .coded(details("dev.busy", &state.profile)));
                }
                Err(TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("cannot lock {}", root.display()));
                }
            }
        }
        Ok(Self { _files: locks })
    }
}

/// The vendor and project directories were canonical when the dev tree was
/// started; one that resolves elsewhere now was moved or replaced by a link.
fn check_root(root: &Path) -> Result<()> {
    let current = root
        .canonicalize()
        .with_context(|| format!("cannot access {}", root.display()))?;
    ensure!(
        current == root,
        "{} now resolves to {}; it moved or became a symbolic link after the dev tree was started",
        root.display(),
        current.display()
    );
    Ok(())
}

/// Replaces `target` atomically, keeping its permissions.
pub(super) fn replace(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().context("export target has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let scratch = Scratch::new(parent)?;
    let staged = scratch.write("replacement", bytes)?;
    if let Ok(meta) = target.metadata() {
        fs::set_permissions(&staged, meta.permissions())?;
    }
    File::open(&staged)?.sync_all()?;
    fs::rename(staged, target).with_context(|| format!("cannot replace {}", target.display()))
}

pub(super) fn recover(repo: &Repo, project_root: &Path, profile: &str) -> Result<()> {
    let path = repo.git_dir().join(PENDING);
    let backup = repo.git_dir().join(BACKUP);
    let err_details = || {
        details("dev.vendor_changed", profile)
            .hint(format!(
                "check each listed file and keep or undo the export's change, then delete {} and run the command again",
                path.display()
            ))
            .next(format!("lunar dev status {profile}"))
    };
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err)
                .context(format!("cannot read {}", path.display()))
                .coded(err_details());
        }
    };
    (|| {
        let pending: Pending = serde_json::from_reader(file)?;
        pending.state.validate(project_root, profile)?;
        let recovery = &pending.recovery;
        let _locks = RootLocks::acquire(
            &pending.state,
            recovery.files.iter().map(|change| &change.file),
        )?;
        // `None`: unreadable; `Some(None)`: missing.
        let current = recovery
            .files
            .iter()
            .map(|change| change.file.digest(&pending.state).ok())
            .collect::<Vec<_>>();
        let changes = || recovery.files.iter().zip(&current);
        let all_old = changes().all(|(change, digest)| digest.as_ref() == Some(&change.old));
        if changes().all(|(change, digest)| digest.as_ref() == Some(&change.new)) {
            let head = repo.head()?;
            if head == recovery.old_head || head == recovery.new_head {
                let branch = repo.branch()?;
                if branch.as_deref() != Some(&recovery.branch) {
                    return Err(anyhow!(
                        "the interrupted dev export belongs to {}, but HEAD is {}",
                        recovery.branch,
                        branch.as_deref().unwrap_or("detached")
                    )
                    .coded(details("dev.history", profile).hint(format!(
                        "switch back with `git switch {}` and run the command again",
                        recovery
                            .branch
                            .strip_prefix("refs/heads/")
                            .unwrap_or(&recovery.branch)
                    ))));
                }
                pending.finish(repo, &head)?;
                progress::note("finished the interrupted dev export");
                return Ok(());
            }
            if !all_old {
                return Err(anyhow!(
                    "the interrupted dev export wrote its files, but HEAD moved to {head}; \
                     it must be {} (before the export) or {} (the exported commits)",
                    recovery.old_head,
                    recovery.new_head
                )
                .coded(
                    details("dev.history", profile).hint(format!(
                        "save later commits, point the branch at {} with `git reset --keep`, run the command again, then reapply them",
                        recovery.new_head
                    )),
                ));
            }
        }
        if all_old {
            discard(repo)?;
            progress::note("discarded the interrupted dev export before any files were written");
            return Ok(());
        }
        // Some files were written and some not, or a file changed since. The
        // export may not be the last writer (another dev tree can export the
        // same bytes), so nothing is undone automatically.
        let lines = changes()
            .map(|(change, digest)| {
                let target = change.file.target(&pending.state)?;
                let saved = |what: &str| match &change.old {
                    Some(old) => format!("{what} {}", backup.join(old).display()),
                    None => "it did not exist before the export".to_string(),
                };
                let state = if digest.as_ref() == Some(&change.old) {
                    "unchanged by the export".to_string()
                } else if digest.as_ref() == Some(&change.new) {
                    format!("written by the export; to undo, {}", match &change.old {
                        Some(_) => saved("copy back"),
                        None => "delete it".to_string(),
                    })
                } else {
                    format!("changed since; {}", saved("its contents before the export are in"))
                };
                Ok(format!("{}: {state}", target.display()))
            })
            .collect::<Result<Vec<_>>>()?;
        Err(anyhow!(
            "cannot finish or discard the interrupted dev export for {profile}:\n{}",
            lines.join("\n")
        ))
    })()
    .default_code(err_details())
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file =
        File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {}", path.display()))
}

fn write_new(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    let mut file =
        File::create_new(path).with_context(|| format!("cannot create {}", path.display()))?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(err).with_context(|| format!("cannot write {}", path.display()));
    }
    Ok(())
}

fn lunar_vendor() -> String {
    crate::config::LUNAR_VENDOR.to_string()
}

fn is_lunar(id: &str) -> bool {
    id == crate::config::LUNAR_VENDOR
}
