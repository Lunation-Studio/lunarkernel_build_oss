mod analyze;
mod export;
mod queue;
mod repo;
mod state;

use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;

use crate::build::{index::VendorIndex, vendor};
use crate::config::lock::Lock;
use crate::config::{Project, is_identifier};
use crate::infra::error::{ErrorDetails, ErrorExt as _, ResultExt as _};
use crate::infra::git;
use crate::infra::home::{Home, remove_tree};
use crate::infra::progress;
use crate::infra::remote::Fetcher;
use crate::infra::report::{EXIT_CONFIG, EXIT_FAILURE, EXIT_VERIFY};
use crate::source::fetch;

use self::analyze::{Kind, analyze};
use self::queue::{Patch, Queue};
use self::repo::{Actor, BRANCH, Commit, Message, Repo, Scratch, Trailer};
use self::state::{Base, BaseContents, Item, ItemKind, PENDING, PROTECTED, STATE, State, sha};

const SCHEMA_VERSION: u32 = 1;
const LOCK: &str = "lunar-dev.lock";
/// The lock of the dev directory itself, beside the trees.
const DIR_LOCK: &str = ".lock";

#[derive(Debug, Serialize)]
pub struct StartReport {
    pub schema_version: u32,
    pub profile: String,
    pub source: String,
    pub tag: String,
    pub base: String,
    pub tree: PathBuf,
    pub vendor_dir: PathBuf,
    /// The repository with features of the session, when it is not
    /// lunar's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub selected: Option<Vec<String>>,
    pub patches: usize,
    pub commits: usize,
}

#[derive(Debug, Serialize)]
pub struct NewReport {
    pub schema_version: u32,
    pub commit: String,
    pub feature: String,
    pub in_order: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub schema_version: u32,
    pub profile: String,
    pub source: String,
    pub tag: String,
    pub base: String,
    pub tree: PathBuf,
    pub vendor_dir: PathBuf,
    pub dirty: bool,
    pub untracked: Vec<String>,
    pub commits: Vec<CommitReport>,
    pub removed: Vec<Change>,
    pub other_branches: Vec<OtherBranches>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Serialize)]
pub struct CommitReport {
    pub commit: String,
    pub subject: String,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub state: CommitState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitState {
    Unchanged,
    Modified,
    New,
    Base,
}

#[derive(Debug, Serialize)]
pub struct Change {
    pub owner: String,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct OtherBranches {
    pub owner: String,
    pub branches: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Problem {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip)]
    hint: Option<String>,
}

impl Problem {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            commit: None,
            hint: None,
        }
    }

    fn at(mut self, commit: &str) -> Self {
        self.commit = Some(commit.to_string());
        self
    }

    fn with_hint(mut self, hint: String) -> Self {
        self.hint = Some(hint);
        self
    }

    pub fn text(&self) -> String {
        match &self.commit {
            Some(commit) => format!("{commit}: {}", self.message),
            None => self.message.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ExportReport {
    pub schema_version: u32,
    pub profile: String,
    pub dry_run: bool,
    pub written: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub renamed: Vec<Rename>,
    pub unchanged: usize,
    pub other_branches: Vec<OtherBranches>,
    pub commits_rewritten: usize,
}

#[derive(Debug, Serialize)]
pub struct Rename {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Serialize)]
pub struct RemoveReport {
    pub schema_version: u32,
    pub profile: String,
    pub removed: PathBuf,
}

pub struct Dev<'a> {
    project: &'a Project,
    home: &'a Home,
}

impl<'a> Dev<'a> {
    pub fn new(project: &'a Project, home: &'a Home) -> Self {
        Self { project, home }
    }

    pub fn start(
        &self,
        profile: &str,
        features: &[String],
        vendor_dir: Option<&Path>,
        fetcher: &dyn Fetcher,
    ) -> Result<StartReport> {
        self.start_of(
            profile,
            features,
            crate::config::LUNAR_VENDOR,
            vendor_dir,
            fetcher,
        )
    }

    /// [`start`](Self::start) of a session about the repository with
    /// features `vendor` (`--vendor`): its working tree `vendor_dir`, or
    /// its local clone, is read and exported to; the other repositories
    /// are read at their locked commits, and only the features of
    /// `vendor` are edited.
    pub fn start_of(
        &self,
        profile: &str,
        features: &[String],
        vendor: &str,
        vendor_dir: Option<&Path>,
        fetcher: &dyn Fetcher,
    ) -> Result<StartReport> {
        self.start_inner(profile, features, vendor, vendor_dir, fetcher)
            .default_code(details("runtime.failed", profile))
    }

    fn start_inner(
        &self,
        profile: &str,
        features: &[String],
        vendor: &str,
        vendor_dir: Option<&Path>,
        fetcher: &dyn Fetcher,
    ) -> Result<StartReport> {
        let root = self.root()?;
        let dir = root.join(".lunar/dev").join(encoded(profile)?);
        let repo = Repo {
            dir,
            tmp: self.tmp()?,
        };
        if repo.dir.symlink_metadata().is_ok() {
            return already_started(&repo, &root, profile);
        }
        let selected = vendor::select(
            self.project,
            self.home,
            &vendor::VendorInput::locked(),
            vendor,
            vendor_dir,
        )?;
        let vendor = selected.id().to_string();
        let vendor_dir = absolute_dir(&selected.root)?;
        let queue = git::isolated(|| {
            Queue::resolve(
                self.project,
                self.home,
                profile,
                &vendor,
                &vendor_dir,
                features,
            )
        })?;
        // The source is fetched as `lunar fetch` fetches it, with the user's git
        // configuration (proxies, URL rewrites, credential helpers); only the
        // commands on the dev repository below ignore it.
        let mut lock = Lock::load(&root)?;
        let tag = fetch::resolve_tag(&queue.source, queue.tag.as_deref(), fetcher)?;
        let fetched = fetch::fetch_source(self.home, &mut lock, &queue.source, &tag)?;
        lock.save(&root)?;
        let bare = self.home.join(fetch::bare_repo_path(&fetched.url))?;
        let parent = repo.dir.parent().expect("dev parent").to_path_buf();
        let owner = owner(&root, profile);
        // The tree is made in a private directory and renamed into place when
        // it is complete, so that a failed start deletes only what it made.
        // Making, publishing and deleting trees happen under the lock of the
        // dev directory; the private directory gets its tree lock before that
        // lock is released, so `sweep` can tell abandoned ones apart.
        let (staging, tree) = {
            let _dir = dir_lock(&parent)?;
            sweep(&parent);
            let staging = Repo {
                dir: private_dir(&parent, &encoded(profile)?)?,
                tmp: repo.tmp.clone(),
            };
            let tree = git::isolated(|| {
                fs::create_dir(staging.git_dir())
                    .with_context(|| format!("cannot create {}", staging.git_dir().display()))?;
                tree_lock(&staging, &owner, true)
            });
            match tree {
                Ok(tree) => (staging, tree),
                Err(err) => {
                    let _ = remove_tree(&staging.dir);
                    return Err(err);
                }
            }
        };
        let result = git::isolated(|| {
            staging.seed(&absolute_dir(&bare)?, &tag, &fetched.commit)?;
            let mut state = State {
                schema_version: SCHEMA_VERSION,
                profile: profile.to_string(),
                source: queue.source.id.clone(),
                branch: queue.source.kmi.branch.clone(),
                kernel_dir: queue.source.layout.kernel_dir.clone(),
                tag,
                base: fetched.commit,
                vendor_dir,
                vendor,
                project_root: root,
                lunar_version: crate::tool::running().version,
                owners: queue.owners.clone(),
                selected: queue.selected.clone(),
                entries: queue
                    .patches
                    .iter()
                    .map(|patch| patch.entry.clone())
                    .collect(),
                items: Vec::new(),
            };
            populate(&staging, &queue, &mut state)?;
            state.create(&staging)?;
            {
                let _dir = dir_lock(&parent)?;
                publish_tree(&staging.dir, &repo.dir, profile)?;
            }
            warn_ignore(&state.project_root, &repo.tmp);
            Ok(StartReport {
                schema_version: SCHEMA_VERSION,
                profile: state.profile,
                source: state.source,
                tag: state.tag,
                base: state.base,
                tree: repo.dir.clone(),
                vendor_dir: state.vendor_dir,
                vendor: (state.vendor != crate::config::LUNAR_VENDOR).then_some(state.vendor),
                selected: (!features.is_empty()).then(|| {
                    state
                        .selected
                        .iter()
                        .map(|owner| owner.trim_start_matches("feature:").to_string())
                        .collect()
                }),
                patches: state.entries.len(),
                commits: state.items.len(),
            })
        });
        // The tree lock is still held, so no `sweep` races this cleanup.
        if result.is_err()
            && let Err(err) = remove_tree(&staging.dir)
        {
            progress::warn(&format!(
                "could not clean up {}: {err:#}",
                staging.dir.display()
            ));
        }
        drop(tree);
        result
    }

    pub fn status(&self, profile: Option<&str>, cwd: &Path) -> Result<StatusReport> {
        self.open(profile, cwd, |repo, state| {
            Ok(analyze(self.home, repo, state, false)?.report)
        })
    }

    pub fn export(
        &self,
        profile: Option<&str>,
        cwd: &Path,
        renumber: bool,
        dry_run: bool,
    ) -> Result<ExportReport> {
        self.open(profile, cwd, |repo, state| {
            export::run(self.home, repo, state, renumber, dry_run)
        })
    }

    pub fn new_commit(
        &self,
        profile: Option<&str>,
        cwd: &Path,
        feature: &str,
        message: Option<&str>,
        all: bool,
    ) -> Result<NewReport> {
        self.open(profile, cwd, |repo, state| {
            let feature = selected_feature(state, feature)?;
            let rank = state
                .rank(&format!("feature:{feature}"))
                .expect("selected feature owner");
            let previous = Commit::log(repo, "HEAD", false)?.pop();
            let in_order = previous
                .as_ref()
                .and_then(|commit| previous_rank(state, commit))
                .is_none_or(|previous| rank >= previous);
            let trailer = format!("Lunar-Feature: {feature}");
            let mut args = Vec::new();
            if all {
                args.push("-a");
            }
            if let Some(message) = message {
                args.extend(["-m", message]);
            }
            args.extend(["--trailer", &trailer]);
            git::interactive_commit(&repo.tmp, &repo.dir, &args).coded(
                details("runtime.failed", &state.profile)
                    .hint("check Git's output and stage the files for the new patch"),
            )?;
            if !in_order {
                progress::warn(&format!(
                    "move this commit after the last patch of {feature} \
                     with `git rebase -i lunar-base` before exporting"
                ));
            }
            Ok(NewReport {
                schema_version: SCHEMA_VERSION,
                commit: repo.head()?,
                feature,
                in_order,
            })
        })
    }

    pub fn remove(&self, profile: Option<&str>, cwd: &Path, force: bool) -> Result<RemoveReport> {
        git::isolated(|| {
            let (root, profile, repo) = self.locate(profile, cwd)?;
            let result =
                (|| {
                    // Even with --force, only a directory that `start` marked
                    // as this project's dev tree of the profile is deleted.
                    let _dir = dir_lock(repo.dir.parent().expect("dev parent"))?;
                    let _lock = tree_lock(&repo, &owner(&root, &profile), false)?;
                    let recovery = state::recover(&repo, &root, &profile);
                    if !force {
                        let mut reasons = Vec::new();
                        if let Err(err) = recovery {
                            reasons.push(format!("{err:#}"));
                        }
                        if repo.git_dir().join(PENDING).exists() {
                            reasons.push("an export recovery file exists".to_string());
                        }
                        match State::load(&repo, &root, &profile)
                            .and_then(|state| analyze(self.home, &repo, &state, false))
                        {
                            Ok(analysis) => {
                                reasons.extend(analysis.report.problems.iter().map(|problem| {
                                    format!("{}: {}", problem.code, problem.text())
                                }));
                                if !analysis.report.untracked.is_empty() {
                                    reasons.push(format!(
                                        "untracked files: {}",
                                        analysis.report.untracked.join(", ")
                                    ));
                                }
                                for commit in analysis.report.commits.iter().filter(|commit| {
                                    matches!(commit.state, CommitState::Modified | CommitState::New)
                                }) {
                                    reasons.push(format!(
                                        "unexported commit {} ({})",
                                        commit.commit, commit.subject
                                    ));
                                }
                                reasons.extend(analysis.report.removed.iter().map(|change| {
                                    format!("unexported removal of {}", change.path)
                                }));
                            }
                            Err(err) => {
                                reasons.push(format!("cannot analyze the dev tree: {err:#}"))
                            }
                        }
                        if let Err(err) = refs_to_keep(&repo, &mut reasons) {
                            reasons.push(format!("cannot inspect local refs: {err:#}"));
                        }
                        if !reasons.is_empty() {
                            return Err(anyhow!(
                                "cannot remove {profile}:\n{}",
                                reasons.join("\n")
                            )
                            .coded(details("dev.unexported", &profile)));
                        }
                    }
                    remove_tree(&repo.dir)?;
                    Ok(RemoveReport {
                        schema_version: SCHEMA_VERSION,
                        profile: profile.clone(),
                        removed: repo.dir.clone(),
                    })
                })();
            result.default_code(details("runtime.failed", &profile))
        })
        .default_code(details("runtime.failed", profile.unwrap_or("<profile>")))
    }

    fn open<T>(
        &self,
        profile: Option<&str>,
        cwd: &Path,
        operation: impl FnOnce(&Repo, &State) -> Result<T>,
    ) -> Result<T> {
        git::isolated(|| {
            let (root, profile, repo) = self.locate(profile, cwd)?;
            let result = (|| {
                let _lock = tree_lock(&repo, &owner(&root, &profile), false)?;
                state::recover(&repo, &root, &profile)?;
                let state = State::load(&repo, &root, &profile)?;
                operation(&repo, &state)
            })();
            result.default_code(details("runtime.failed", &profile))
        })
        .default_code(details("runtime.failed", profile.unwrap_or("<profile>")))
    }

    fn locate(&self, profile: Option<&str>, cwd: &Path) -> Result<(PathBuf, String, Repo)> {
        let root = self.root()?;
        let dev = root.join(".lunar/dev");
        let name = match profile {
            Some(profile) => {
                let dir = dev.join(encoded(profile)?);
                if !dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    return Err(not_started(profile));
                }
                profile.to_string()
            }
            None => choose(&dev, cwd)?,
        };
        let repo = Repo {
            dir: dev.join(encoded(&name)?),
            tmp: self.tmp()?,
        };
        Ok((root, name, repo))
    }

    fn root(&self) -> Result<PathBuf> {
        absolute_dir(&self.project.root)
    }

    fn tmp(&self) -> Result<PathBuf> {
        absolute_dir(&self.home.tmp_dir()?)
    }
}

fn absolute_dir(dir: &Path) -> Result<PathBuf> {
    let absolute = dir
        .canonicalize()
        .with_context(|| format!("cannot access {}", dir.display()))?;
    ensure!(
        absolute.to_str().is_some(),
        "dev needs a UTF-8 path for {}",
        dir.display()
    );
    Ok(absolute)
}

fn encoded(profile: &str) -> Result<String> {
    if !profile.split('/').all(is_identifier) {
        return Err(anyhow!("invalid profile name {profile:?}")
            .coded(details("cli.argument_invalid", "<profile>")));
    }
    Ok(profile.replace('/', "+"))
}

fn choose(dev: &Path, cwd: &Path) -> Result<String> {
    let entries = match fs::read_dir(dev) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(not_started("<profile>")),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", dev.display())),
    };
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(encoded) = entry.file_name().into_string() else {
            continue;
        };
        let profile = encoded.replace('+', "/");
        if !profile.split('/').all(is_identifier) {
            continue;
        }
        let dir = entry.path();
        if ![STATE, PENDING]
            .iter()
            .any(|name| dir.join(".git").join(name).is_file())
        {
            continue;
        }
        if dir.canonicalize().is_ok_and(|dir| cwd.starts_with(dir)) {
            return Ok(profile);
        }
        names.push(profile);
    }
    match names.as_slice() {
        [] => Err(not_started("<profile>")),
        [name] => Ok(name.clone()),
        _ => {
            names.sort();
            let mut error = details("dev.ambiguous", "<profile>");
            for name in &names {
                error = error.next(format!("lunar dev status {name}"));
            }
            Err(anyhow!("several dev trees exist: {}", names.join(", ")).coded(error))
        }
    }
}

fn not_started(profile: &str) -> anyhow::Error {
    let message = if profile == "<profile>" {
        "no dev tree exists".to_string()
    } else {
        format!("no dev tree exists for {profile}")
    };
    anyhow!(message).coded(details("dev.not_started", profile))
}

fn already_started(repo: &Repo, root: &Path, profile: &str) -> Result<StartReport> {
    if repo.git_dir().join(PENDING).is_file() {
        git::isolated(|| {
            let _lock = tree_lock(repo, &owner(root, profile), false)?;
            state::recover(repo, root, profile)
        })?;
    }
    Err(anyhow!(
        "dev tree for {profile} already exists at {}",
        repo.dir.display()
    )
    .coded(details("dev.exists", profile)))
}

struct TreeLock(File);

impl Drop for TreeLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The contents of a dev tree's lock file: the project and the profile that
/// own the tree.
fn owner(root: &Path, profile: &str) -> String {
    format!("{}\n{profile}\n", root.display())
}

/// Locks the dev tree. Its lock file, which `start` creates first, marks a
/// directory as the dev tree of `owner`; nothing else is opened or deleted.
fn tree_lock(repo: &Repo, owner: &str, create: bool) -> Result<TreeLock> {
    let path = repo.git_dir().join(LOCK);
    let not_marked = || {
        anyhow!(
            "{} is not this project's dev tree of the profile, made by `lunar dev start`; \
             delete it by hand if it is not needed",
            repo.dir.display()
        )
        .coded(details("dev.not_started", "<profile>"))
    };
    let marked = repo
        .git_dir()
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_dir())
        && path.symlink_metadata().is_ok_and(|meta| meta.is_file());
    if !create && !marked {
        return Err(not_marked());
    }
    let mut file = File::options()
        .read(true)
        .write(true)
        .create_new(create)
        .open(&path)
        .context("cannot open the dev tree lock")?;
    match file.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => {
            return Err(
                anyhow!("another lunar dev command is using {}", repo.dir.display())
                    .coded(details("dev.busy", "<profile>")),
            );
        }
        Err(TryLockError::Error(err)) => {
            return Err(err).context("cannot lock the dev tree");
        }
    }
    if create {
        file.write_all(owner.as_bytes())
            .and_then(|()| file.sync_all())
            .context("cannot write the dev tree lock")?;
    } else {
        // The owner is read from the locked file, which the path must still
        // name.
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .context("cannot read the dev tree lock")?;
        let opened = file.metadata()?;
        let named = path.symlink_metadata();
        if bytes != owner.as_bytes()
            || !named.is_ok_and(|named| named.dev() == opened.dev() && named.ino() == opened.ino())
        {
            return Err(not_marked());
        }
    }
    Ok(TreeLock(file))
}

/// Serializes making, publishing and deleting trees in the dev directory,
/// also between projects that share it through a link.
struct DirLock(File);

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn dir_lock(dev: &Path) -> Result<DirLock> {
    fs::create_dir_all(dev).with_context(|| format!("cannot create {}", dev.display()))?;
    let path = dev.join(DIR_LOCK);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("cannot lock {}", path.display()))?;
    Ok(DirLock(file))
}

/// Deletes the private directories of `start` runs that were killed: their
/// tree lock is free, or they have none. Call it under the directory lock; a
/// running `start` takes its tree lock before it releases that lock.
fn sweep(dev: &Path) {
    let Ok(entries) = fs::read_dir(dev) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with('.') && name.contains(".start-"))
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let dir = entry.path();
        let lock = dir.join(".git").join(LOCK);
        let abandoned = match lock.symlink_metadata() {
            Err(err) => err.kind() == ErrorKind::NotFound,
            Ok(meta) => {
                meta.is_file()
                    && File::options()
                        .read(true)
                        .write(true)
                        .open(&lock)
                        .is_ok_and(|file| file.try_lock().is_ok())
            }
        };
        if abandoned {
            match remove_tree(&dir) {
                Ok(()) => progress::note(&format!(
                    "removed {}, left by an interrupted lunar dev start",
                    dir.display()
                )),
                Err(err) => progress::warn(&format!("could not remove {}: {err:#}", dir.display())),
            }
        }
    }
}

/// A new private directory next to the dev trees, for a tree being made.
fn private_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!(".{name}.start-{}-{id}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", dir.display()));
            }
        }
    }
}

/// Renames a complete tree into place; another tree that appeared there in
/// the meantime stays.
fn publish_tree(staging: &Path, target: &Path, profile: &str) -> Result<()> {
    let exists = || {
        anyhow!(
            "dev tree for {profile} already exists at {}",
            target.display()
        )
        .coded(details("dev.exists", profile))
    };
    if target.symlink_metadata().is_ok() {
        return Err(exists());
    }
    match fs::rename(staging, target) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(exists())
        }
        Err(err) => Err(err).with_context(|| format!("cannot create {}", target.display())),
    }
}

fn warn_ignore(root: &Path, tmp: &Path) {
    let repo = Repo {
        dir: root.to_path_buf(),
        tmp: tmp.to_path_buf(),
    };
    if repo
        .text(&["rev-parse", "--is-inside-work-tree"])
        .as_deref()
        .is_ok_and(|inside| inside == "true")
        && repo
            .optional(&["check-ignore", "-q", ".lunar/dev"])
            .is_ok_and(|ignored| ignored.is_none())
    {
        progress::warn("add .lunar/ to the project's .gitignore to keep dev trees out of Git");
    }
}

fn selected_feature(state: &State, feature: &str) -> Result<String> {
    let selected = |id: &str| state.selected.contains(&format!("feature:{id}"));
    if selected(feature) {
        return Ok(feature.to_string());
    }
    if let Some(ids) = VendorIndex::from_dir(&state.vendor_dir)
        .ok()
        .and_then(|index| index.ids_of(feature))
        && let [id] = ids.as_slice()
        && selected(id)
    {
        return Ok(id.clone());
    }
    Err(anyhow!(
        "{feature:?} does not name one selected feature of {}",
        state.profile
    )
    .coded(details("dev.commit_invalid", &state.profile)))
}

fn previous_rank(state: &State, commit: &Commit) -> Option<usize> {
    if commit.sha == state.base {
        return None;
    }
    let [(trailer, value)] = commit.trailers.as_slice() else {
        return None;
    };
    let kind = match trailer {
        Trailer::Patch => Kind::Patch(
            state
                .entries
                .iter()
                .position(|entry| &entry.path == value)?,
        ),
        Trailer::Feature => return state.rank(&format!("feature:{value}")),
        Trailer::Base => Kind::Base(state.items.iter().find_map(|item| match &item.kind {
            ItemKind::Base { base } if &base.id == value => Some(base.clone()),
            _ => None,
        })?),
    };
    Some(kind.interval(state).1)
}

fn refs_to_keep(repo: &Repo, reasons: &mut Vec<String>) -> Result<()> {
    if repo
        .optional(&["rev-parse", "--verify", "-q", "refs/stash"])?
        .is_some()
    {
        reasons.push("the dev tree has a stash".to_string());
    }
    let head = repo.head()?;
    let branch = repo.branch()?;
    let refs = repo.text(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/heads/",
    ])?;
    for (tip, name) in refs.lines().filter_map(|line| line.split_once(' ')) {
        if Some(name) != branch.as_deref() && !repo.ancestor(tip, &head)? {
            reasons.push(format!(
                "local branch {} is not merged into HEAD",
                name.trim_start_matches("refs/heads/")
            ));
        }
    }
    Ok(())
}

/// Whether a selected owner ranks strictly between `low` and `high`.
fn selected_between(state: &State, low: usize, high: usize) -> bool {
    state
        .selected
        .iter()
        .filter_map(|owner| state.rank(owner))
        .any(|rank| low < rank && rank < high)
}

fn populate(repo: &Repo, queue: &Queue, state: &mut State) -> Result<()> {
    let scratch = Scratch::new(&repo.git_dir())?;
    let mut head = state.base.clone();
    let date = repo.text(&["show", "-s", "--format=%cI", &head])?;
    if queue.remove_protected {
        let mut seen = BTreeSet::new();
        let mut deleted = Vec::new();
        for file in &queue.source.layout.protected_exports {
            match repo.dir.join(file).symlink_metadata() {
                Ok(meta) => {
                    ensure!(
                        !meta.is_dir(),
                        "cannot delete protected exports directory {file}"
                    );
                    if seen.insert(file) {
                        deleted.push(file.clone());
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => (),
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("cannot inspect protected exports {file}"));
                }
            }
        }
        repo.delete(None, &deleted)?;
        let base = Base {
            id: PROTECTED.to_string(),
            contents: BaseContents::Delete { deleted },
        };
        let message = base_message(
            repo,
            &scratch,
            &date,
            &base.id,
            b"lunar dev: delete protected exports\n",
        )?;
        head = append(
            repo,
            &scratch,
            state,
            &head,
            ItemKind::Base { base },
            &message,
        )?;
    }
    let mut cursor = 0;
    let mut runs = 0;
    while let Some(patch) = queue.patches.get(cursor) {
        if state.selected.contains(&patch.entry.origin) {
            let message = install_patch(repo, &scratch, state, patch, &date, true)?;
            head = append(
                repo,
                &scratch,
                state,
                &head,
                ItemKind::Patch { entry: cursor },
                &message,
            )
            .with_context(|| {
                format!(
                    "cannot commit patch {} ({})",
                    patch.entry.path, patch.entry.origin
                )
            })
            .coded(details("dev.patch_failed", &state.profile))?;
            cursor += 1;
        } else {
            let first = cursor;
            let mut previous = None;
            while let Some(patch) = queue
                .patches
                .get(cursor)
                .filter(|patch| !state.selected.contains(&patch.entry.origin))
            {
                // A run ends before the rank of a selected feature without
                // patches, so that a new patch of it has a place between runs.
                let rank = state.rank(&patch.entry.origin).expect("known owner");
                if previous.is_some_and(|previous| selected_between(state, previous, rank)) {
                    break;
                }
                install_patch(repo, &scratch, state, patch, &date, false)?;
                cursor += 1;
                previous = Some(rank);
            }
            runs += 1;
            let paths = state.entries[first..cursor]
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>();
            let text = format!(
                "lunar dev: {} patches of features not selected\n\n{}\n",
                paths.len(),
                paths.join("\n")
            );
            let base = Base {
                id: format!("run-{runs}"),
                contents: BaseContents::Run {
                    entries: (first..cursor).collect(),
                },
            };
            let message = base_message(repo, &scratch, &date, &base.id, text.as_bytes())?;
            head = append(
                repo,
                &scratch,
                state,
                &head,
                ItemKind::Base { base },
                &message,
            )?;
        }
    }
    Ok(())
}

fn install_patch(
    repo: &Repo,
    scratch: &Scratch,
    state: &State,
    patch: &Patch,
    date: &str,
    selected: bool,
) -> Result<Message> {
    (|| {
        let mut message = repo.mail(scratch, &patch.file, &patch.entry.path, date)?;
        ensure!(
            !repo.owns_message(scratch, &message.text)?,
            "patch message already has a Lunar-Patch, Lunar-Feature or Lunar-Base trailer"
        );
        repo.apply(&patch.file, None)?;
        ensure!(
            sha(&fs::read(&patch.file)?) == patch.entry.sha256,
            "patch changed while it was being applied"
        );
        if selected {
            message.text =
                repo.add_trailer(scratch, &message.text, Trailer::Patch, &patch.entry.path)?;
        }
        Ok(message)
    })()
    .with_context(|| {
        format!(
            "patch {} ({}) failed to apply",
            patch.entry.path, patch.entry.origin
        )
    })
    .coded(details("dev.patch_failed", &state.profile))
}

fn base_message(
    repo: &Repo,
    scratch: &Scratch,
    date: &str,
    id: &str,
    message: &[u8],
) -> Result<Message> {
    Ok(Message {
        text: repo.add_trailer(scratch, message, Trailer::Base, id)?,
        author: Actor::lunar(date),
        committer: Actor::lunar(date),
    })
}

fn append(
    repo: &Repo,
    scratch: &Scratch,
    state: &mut State,
    head: &str,
    kind: ItemKind,
    message: &Message,
) -> Result<String> {
    let tree = repo.write_tree(None)?;
    let commit = repo.commit(scratch, head, &tree, message)?;
    repo.update(BRANCH, &commit, head)?;
    state.items.push(Item {
        commit: commit.clone(),
        kind,
    });
    Ok(commit)
}

fn details(code: &'static str, profile: &str) -> ErrorDetails {
    let status = format!("lunar dev status {profile}");
    let start = format!("lunar dev start {profile}");
    let (exit, hint, next) = match code {
        "cli.argument_invalid" => (
            EXIT_CONFIG,
            "check the profile, its source layout and the features selected by the profile",
            format!("lunar profile show {profile}"),
        ),
        "dev.exists" => (
            EXIT_CONFIG,
            "use the existing dev tree or remove it before starting again",
            status,
        ),
        "dev.not_started" => (
            EXIT_CONFIG,
            "start a dev tree for the profile you want to edit",
            start,
        ),
        "dev.ambiguous" => {
            return ErrorDetails::new(code)
                .exit_code(EXIT_CONFIG)
                .hint("pass a profile name or run the command from its dev tree");
        }
        "dev.patch_failed" => (
            EXIT_FAILURE,
            "fix the patch or its ownership trailers and start the dev tree again",
            format!("lunar build {profile} --plan"),
        ),
        "dev.dirty" => (
            EXIT_VERIFY,
            "finish the Git operation or commit or discard tracked changes before exporting",
            "git status".to_string(),
        ),
        "dev.history" => (
            EXIT_VERIFY,
            "check out a local branch based on the original lunar-base and check the saved dev state",
            status,
        ),
        "dev.unowned" => (
            EXIT_VERIFY,
            "amend the commit with a Lunar-Feature trailer or create it with lunar dev new",
            "git commit --amend --trailer \"Lunar-Feature: <id>\"".to_string(),
        ),
        "dev.commit_invalid" => (
            EXIT_VERIFY,
            "give each nonempty commit one valid ownership trailer and keep generated files out of it",
            status,
        ),
        "dev.order" => (
            EXIT_VERIFY,
            "move the commits to the indicated positions in build order",
            "git rebase -i lunar-base".to_string(),
        ),
        "dev.base_changed" => (
            EXIT_VERIFY,
            "restore the missing or changed Lunar-Base commits in their original order",
            "git rebase -i lunar-base".to_string(),
        ),
        "dev.vendor_changed" => (
            EXIT_VERIFY,
            "undo the changes to the patch inputs or remove the dev tree and start it again",
            format!("lunar dev remove {profile}"),
        ),
        "dev.export_failed" => (
            EXIT_FAILURE,
            "review the named commit or files and check the dev tree before retrying the export",
            status,
        ),
        "dev.busy" => (
            EXIT_FAILURE,
            "wait until the other lunar dev command has finished, then run this one again",
            status,
        ),
        "dev.unexported" => (
            EXIT_VERIFY,
            "export the work or use --force if you want to discard it",
            format!("lunar dev export {profile}"),
        ),
        _ => (
            EXIT_FAILURE,
            "check the Git repository and its files before retrying the command",
            status,
        ),
    };
    let mut error = ErrorDetails::new(code)
        .hint(hint)
        .next(next)
        .exit_code(exit);
    if code == "dev.exists" {
        error = error.next(format!("lunar dev remove {profile}"));
    }
    error
}

#[cfg(test)]
mod tests;
