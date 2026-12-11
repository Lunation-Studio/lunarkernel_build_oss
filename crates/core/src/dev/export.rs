use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};

use crate::build::feature::MANIFEST_FILE;
use crate::build::manifest::manifest::OriginKind;
use crate::build::manifest::{Manifest, layout};
use crate::build::problem::codes;
use crate::infra::error::{ErrorExt as _, ResultExt as _};
use crate::infra::home::Home;
use crate::infra::progress;

use super::analyze::{self, Analysis, Analyzed, Kind};
use super::queue::Queue;
use super::repo::{Repo, Scratch, Trailer, edit_trailer};
use super::state::{
    self, Base, BaseContents, Entry, FileChange, FileKey, Item, ItemKind, Pending, Recovery,
    RootLocks, State, replace, sha,
};
use super::{CommitState, ExportReport, Rename, SCHEMA_VERSION, details};

pub(super) fn run(
    home: &Home,
    repo: &Repo,
    state: &State,
    renumber: bool,
    dry_run: bool,
) -> Result<ExportReport> {
    let attempt = || -> Result<ExportReport> {
        let analysis = analyze::analyze(home, repo, state, renumber)?;
        analyze::refuse(state, &analysis.report.problems)?;
        let queue = analysis.queue.as_ref().expect("analysis checked the queue");
        let scratch = Scratch::new(&repo.git_dir())?;
        let plan = Plan::build(repo, state, queue, &analysis, &scratch, renumber, dry_run)?;
        plan.verify(repo, state, &analysis, &scratch)?;
        if !dry_run {
            #[cfg(test)]
            if let Some(hook) = BEFORE_PUBLISH.with(|hook| hook.borrow_mut().take()) {
                hook();
            }
            plan.publish(home, repo, state, &analysis, &scratch)?;
        }
        if plan.report.written.iter().any(|path| {
            state
                .entries
                .iter()
                .any(|entry| entry.origin == "profile" && &entry.path == path)
        }) {
            progress::note("a profile patch is shared by every profile that lists it");
        }
        Ok(plan.report)
    };
    attempt().default_code(details("dev.export_failed", &state.profile))
}

#[cfg(test)]
thread_local! {
    /// Runs once between planning and publishing an export, for tests that
    /// change the vendor tree in between, as another export could.
    pub(super) static BEFORE_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

struct Plan {
    report: ExportReport,
    entries: Vec<(Entry, Vec<u8>)>,
    steps: Vec<Step>,
    guards: BTreeMap<FileKey, Option<String>>,
    writes: BTreeMap<FileKey, Option<Vec<u8>>>,
    /// The features whose patches the export changes.
    features: Vec<String>,
}

struct Step {
    kind: ItemKind,
    rewrite: Option<String>,
}

impl Plan {
    fn build(
        repo: &Repo,
        state: &State,
        queue: &Queue,
        analysis: &Analysis,
        scratch: &Scratch,
        renumber: bool,
        dry_run: bool,
    ) -> Result<Self> {
        let mut plan = Self {
            report: ExportReport {
                schema_version: SCHEMA_VERSION,
                profile: state.profile.clone(),
                dry_run,
                written: Vec::new(),
                added: Vec::new(),
                removed: Vec::new(),
                renamed: Vec::new(),
                unchanged: 0,
                other_branches: Vec::new(),
                commits_rewritten: 0,
            },
            entries: Vec::new(),
            steps: Vec::new(),
            guards: BTreeMap::new(),
            writes: BTreeMap::new(),
            features: Vec::new(),
        };
        // The patches of other repositories are not in the session's
        // tree: the queue read again checks them at their locked commits.
        for entry in state
            .entries
            .iter()
            .filter(|entry| !queue.foreign.contains(&entry.origin))
        {
            plan.guards.insert(entry.file(), Some(entry.sha256.clone()));
        }
        let old: BTreeMap<_, _> = state
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry))
            .collect();
        let mut touched = BTreeSet::new();
        let mut order = Numbers {
            renumber,
            per_owner: BTreeMap::new(),
            per_directory: BTreeMap::new(),
        };
        for item in &analysis.commits {
            match &item.kind {
                Kind::Base(base) => {
                    let mut base = base.clone();
                    if let BaseContents::Run { entries } = &mut base.contents {
                        for entry in entries {
                            let patch = &queue.patches[*entry];
                            *entry = plan.entries.len();
                            plan.entries
                                .push((patch.entry.clone(), patch.bytes.clone()));
                        }
                    }
                    plan.steps.push(Step {
                        kind: ItemKind::Base { base },
                        rewrite: None,
                    });
                }
                Kind::Patch(index) => {
                    let (entry, bytes) =
                        plan.patch(repo, state, queue, scratch, item, &mut order)?;
                    let prior = &state.entries[*index];
                    let rewrite = (prior.path != entry.path).then(|| entry.path.clone());
                    if rewrite.is_some() {
                        plan.report.renamed.push(Rename {
                            from: prior.path.clone(),
                            to: entry.path.clone(),
                        });
                        touched.insert(prior.origin.as_str());
                    }
                    if item.state == CommitState::Modified {
                        plan.report.written.push(entry.path.clone());
                        touched.insert(prior.origin.as_str());
                    } else if rewrite.is_none() {
                        plan.report.unchanged += 1;
                    }
                    plan.push(entry, bytes, rewrite);
                }
                Kind::New(owner) => {
                    let (entry, bytes) =
                        plan.patch(repo, state, queue, scratch, item, &mut order)?;
                    plan.report.added.push(entry.path.clone());
                    touched.insert(owner.as_str());
                    let rewrite = Some(entry.path.clone());
                    plan.push(entry, bytes, rewrite);
                }
            }
        }
        for change in &analysis.report.removed {
            plan.report.removed.push(change.path.clone());
            touched.insert(change.owner.as_str());
        }
        plan.report.other_branches = analyze::other_branches(state, queue, &touched);

        let mut kept = BTreeSet::new();
        for (entry, bytes) in &plan.entries {
            ensure!(
                kept.insert(entry.path.as_str()),
                "the export plans more than one patch at {}",
                entry.path
            );
            let key = entry.file();
            if let Some(prior) = old.get(entry.path.as_str()) {
                ensure!(
                    prior.origin == entry.origin,
                    "{} would overwrite a patch owned by {}",
                    entry.path,
                    prior.origin
                );
                if prior.sha256 != entry.sha256 {
                    plan.writes.insert(key, Some(bytes.clone()));
                }
            } else {
                let target = key.output(state)?;
                match target.symlink_metadata() {
                    Ok(_) => {
                        return Err(anyhow!(
                            "{} already exists outside the current patch queue",
                            target.display()
                        ));
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => (),
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("cannot inspect {}", target.display()));
                    }
                }
                plan.guards.insert(key.clone(), None);
                plan.writes.insert(key, Some(bytes.clone()));
            }
        }
        for entry in &state.entries {
            if !kept.contains(entry.path.as_str()) {
                plan.writes.insert(entry.file(), None);
            }
        }
        for owner in &state.owners {
            let Some(id) = owner.strip_prefix("feature:") else {
                continue;
            };
            if !touched.contains(owner.as_str()) {
                continue;
            }
            // A build applies a feature's patches in file name order: the
            // exported names must keep the order of the commits.
            let list = plan
                .entries
                .iter()
                .filter(|(entry, _)| &entry.origin == owner)
                .map(|(entry, _)| relative_patch(id, &entry.path).map(str::to_owned))
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                list.is_sorted(),
                "the exported patches of {id} would apply in another order than their commits ({}); use --renumber",
                list.join(", ")
            );
            plan.features.push(id.to_owned());
        }
        plan.check_manifests(state)?;
        plan.check_destinations(state)?;
        plan.report.commits_rewritten = plan
            .steps
            .iter()
            .position(|step| step.rewrite.is_some())
            .map_or(0, |first| plan.steps.len() - first);
        Ok(plan)
    }

    /// Refuses an export that would change what the manifest of a feature
    /// in [`Self::features`] must say, since export does not edit
    /// manifests: a feature without objects takes support.branches from its
    /// patch directories (and writes it only while it has none), and a
    /// backport that leaves origin.basis out takes it from the cherry-pick
    /// lines of its patches. The patches are taken as they would be after
    /// the export: the managed branches from the plan, the others from
    /// disk. Runs again under the export locks, when another export may
    /// have changed the other branches.
    /// Refuses an export that would write into the working tree of the
    /// session's repository outside the directory of a selected feature:
    /// the patches of every other feature, and of other repositories,
    /// are never written.
    fn check_destinations(&self, state: &State) -> Result<()> {
        for key in self.writes.keys().filter(|key| !key.project) {
            let below = state.selected.iter().any(|owner| {
                owner
                    .strip_prefix("feature:")
                    .is_some_and(|id| key.path.starts_with(&format!("{id}/")))
            });
            ensure!(
                below,
                "export would write {} in {}, outside the selected features of repository {}",
                key.path,
                state.vendor_dir.display(),
                state.vendor
            );
        }
        Ok(())
    }

    fn check_manifests(&self, state: &State) -> Result<()> {
        let refuse = |message: String, hint: &str| {
            Err(anyhow!(message).coded(details("dev.commit_invalid", &state.profile).hint(hint)))
        };
        // A redundant written key is a lint, which the project may lower.
        let redundant_fails = crate::build::levels::verdict(codes::W_REDUNDANT).level
            == Some(crate::build::problem::Level::Error);
        for id in &self.features {
            let owner = format!("feature:{id}");
            let dir = state.vendor_dir.join(id);
            let mut paths = Vec::new();
            crate::build::manifest::walk_files(&dir, "", &mut paths)?;
            let text = fs::read_to_string(dir.join(MANIFEST_FILE))
                .with_context(|| format!("cannot read {id}/{MANIFEST_FILE}"))?;
            // A manifest that does not parse fails the profile already.
            let Ok(manifest) = Manifest::parse(&text) else {
                continue;
            };
            let planned = self
                .entries
                .iter()
                .filter(|(entry, _)| entry.origin == owner)
                .map(|(entry, bytes)| Ok((relative_patch(id, &entry.path)?, bytes.as_slice())))
                .collect::<Result<BTreeMap<&str, &[u8]>>>()?;
            let (lists, _) = layout::patch_lists(&paths);
            let parent = |path: &str| path.rsplit_once('/').map(|(dir, _)| dir.to_owned());
            let queued: BTreeSet<String> = state
                .entries
                .iter()
                .filter(|entry| entry.origin == owner)
                .filter_map(|entry| relative_patch(id, &entry.path).ok().and_then(parent))
                .collect();
            let branch_dir = |branch: &str| format!("{}/{branch}", layout::PATCHES_DIR);
            let before: BTreeSet<String> = lists.keys().map(|b| branch_dir(b)).collect();
            let mut after: BTreeSet<String> = before
                .iter()
                .filter(|dir| !queued.contains(*dir))
                .cloned()
                .collect();
            after.extend(planned.keys().filter_map(|path| parent(path)));
            if before != after && layout::has_no_objects(&paths) {
                let written: BTreeSet<String> = manifest
                    .support
                    .branches
                    .iter()
                    .map(|b| branch_dir(b))
                    .collect();
                // Its first patch directory makes a written list that names
                // just that branch redundant.
                let redundant = before.is_empty() && written == after;
                if !redundant || redundant_fails {
                    let (verb, dir) = match after.difference(&before).next() {
                        Some(dir) => ("add the first patch of", dir),
                        None => (
                            "remove the last patch of",
                            before.difference(&after).next().expect("the sets differ"),
                        ),
                    };
                    return refuse(
                        format!(
                            "{id} has no objects, so its patch directories are its support.branches: this export would {verb} {id}/{dir}/, which changes what its manifest must say"
                        ),
                        "make this change in the vendor repository by hand: support.branches is written while the feature has no patch directory and left out while it has some",
                    );
                }
            }
            if manifest.origin.kind != OriginKind::Backport {
                continue;
            }
            let kept = lists
                .iter()
                .filter(|(branch, _)| !queued.contains(&branch_dir(branch)))
                .flat_map(|(_, files)| files)
                .map(|path| fs::read(dir.join(path)).ok());
            let exported = planned.values().map(|bytes| Some(bytes.to_vec()));
            let texts = kept
                .chain(exported)
                .map(|bytes| bytes.map(|b| String::from_utf8_lossy(&b).into_owned()));
            let Some(picks) = layout::cherry_picks(texts) else {
                continue;
            };
            let missing = manifest.origin.basis.is_empty();
            if let Some(problem) = layout::basis_problem(&manifest.origin.basis, &picks)
                && (missing || redundant_fails)
            {
                return refuse(
                    format!(
                        "{id} is a backport whose origin.basis follows the cherry-pick lines of its patches: after this export {problem}, which changes what its manifest must say"
                    ),
                    "keep the \"(cherry picked from commit <sha>)\" lines of the commit messages as they are, or change origin.basis in the vendor repository by hand",
                );
            }
        }
        Ok(())
    }

    fn push(&mut self, entry: Entry, bytes: Vec<u8>, rewrite: Option<String>) {
        let kind = ItemKind::Patch {
            entry: self.entries.len(),
        };
        self.steps.push(Step { kind, rewrite });
        self.entries.push((entry, bytes));
    }

    fn patch(
        &self,
        repo: &Repo,
        state: &State,
        queue: &Queue,
        scratch: &Scratch,
        item: &Analyzed,
        order: &mut Numbers,
    ) -> Result<(Entry, Vec<u8>)> {
        let previous = match item.kind {
            Kind::Patch(index) => Some(&queue.patches[index]),
            _ => None,
        };
        let owner = match &item.kind {
            Kind::Patch(index) => &state.entries[*index].origin,
            Kind::New(owner) => owner,
            Kind::Base(_) => unreachable!("base entries use their original patches"),
        };
        let mut export_commit = item.commit.sha.clone();
        let bytes = if item.state == CommitState::Unchanged {
            previous.expect("unchanged patch").bytes.clone()
        } else {
            let trailer = if previous.is_some() {
                Trailer::Patch
            } else {
                Trailer::Feature
            };
            let mut message = repo.message(&item.commit.sha)?;
            message.text = edit_trailer(&message.text, trailer, None)?;
            export_commit = repo.commit(
                scratch,
                &item.commit.parents[0],
                &item.commit.tree,
                &message,
            )?;
            let bytes = repo.format_patch(scratch, &export_commit, None)?;
            let file = scratch.write("export.patch", &bytes)?;
            let display = previous.map_or("new.patch", |patch| patch.entry.path.as_str());
            let imported = analyze::imported_message(repo, scratch, &file, display)?;
            if !analyze::same_message(&imported, &message.text) {
                let subject = |text: &[u8]| {
                    String::from_utf8_lossy(
                        text.split(|byte| *byte == b'\n').next().unwrap_or_default(),
                    )
                    .trim_end()
                    .to_string()
                };
                let (problem, hint) = if subject(&imported) == subject(&message.text) {
                    (
                        "git mailinfo ends its message at a line \"---\", a diff or a scissors line"
                            .to_string(),
                        "reword the commit with `git rebase -i lunar-base` so that its message has no such line",
                    )
                } else {
                    (
                        format!(
                            "its subject reads back as {:?} (git mailinfo drops prefixes such as \"Re:\" and repeated spaces)",
                            subject(&imported)
                        ),
                        "reword the subject with `git rebase -i lunar-base`",
                    )
                };
                return Err(anyhow!(
                    "the message of commit {} changes when the patch is read back: {problem}",
                    item.commit.sha
                )
                .coded(details("dev.commit_invalid", &state.profile).hint(hint)));
            }
            bytes
        };
        let list_key = owner
            .strip_prefix("feature:")
            .map(|id| queue.features[id].key.clone());
        let display = if let Some(previous) = previous
            && (!order.renumber || list_key.is_none())
        {
            previous.entry.path.clone()
        } else {
            let dir = if let Some(previous) = previous {
                patch_parent(&previous.entry.path)?
            } else if let Some(last) = state
                .entries
                .iter()
                .rfind(|entry| &entry.origin == owner && entry.list_key == list_key)
            {
                patch_parent(&last.path)?
            } else {
                PathBuf::from(owner.strip_prefix("feature:").expect("new feature owner"))
                    .join("patches")
                    .join(&state.branch)
            };
            let sequence = order.next(owner, &state.vendor_dir.join(&dir))?;
            let dest = Scratch::new(&repo.git_dir())?;
            let output = dest.join("patches");
            repo.format_patch(scratch, &export_commit, Some((&output, sequence)))?;
            let mut names = output.read_dir()?;
            let name = names
                .next()
                .context("git did not generate a patch filename")??
                .file_name();
            ensure!(
                names.next().is_none(),
                "git generated more than one patch filename"
            );
            dir.join(name)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow!("git generated a non-UTF-8 patch filename"))?
        };
        let entry = Entry {
            origin: owner.clone(),
            path: display,
            sha256: sha(&bytes),
            list_key,
        };
        Ok((entry, bytes))
    }

    fn verify(
        &self,
        repo: &Repo,
        state: &State,
        analysis: &Analysis,
        scratch: &Scratch,
    ) -> Result<()> {
        let index = scratch.join("verify-index");
        repo.read_tree(&index, &state.base)?;
        let apply = |entry: usize| -> Result<()> {
            let (entry, bytes) = &self.entries[entry];
            let file = scratch.write("verify.patch", bytes)?;
            repo.apply(&file, Some(&index))
                .with_context(|| format!("cannot apply {}", entry.path))
        };
        for (step, item) in self.steps.iter().zip(&analysis.commits) {
            let verify = || {
                match &step.kind {
                    ItemKind::Patch { entry } => apply(*entry)?,
                    ItemKind::Base {
                        base:
                            Base {
                                contents: BaseContents::Run { entries },
                                ..
                            },
                    } => {
                        for entry in entries {
                            apply(*entry)?;
                        }
                    }
                    ItemKind::Base {
                        base:
                            Base {
                                contents: BaseContents::Delete { deleted },
                                ..
                            },
                    } => repo.delete(Some(&index), deleted)?,
                }
                ensure!(
                    repo.write_tree(Some(&index))? == item.commit.tree,
                    "the patches produce a different tree"
                );
                Ok(())
            };
            verify().with_context(|| format!("cannot reproduce commit {}", item.commit.sha))?;
        }
        let head_tree = repo.text(&["rev-parse", &format!("{}^{{tree}}", analysis.head)])?;
        ensure!(
            repo.write_tree(Some(&index))? == head_tree,
            "the exported queue does not reproduce HEAD {}",
            analysis.head
        );
        Ok(())
    }

    fn publish(
        &self,
        home: &Home,
        repo: &Repo,
        state: &State,
        analysis: &Analysis,
        scratch: &Scratch,
    ) -> Result<()> {
        let branch = analysis
            .branch
            .as_ref()
            .expect("analysis requires a local branch");
        let (items, head) = self.rewrite(repo, state, analysis, scratch)?;
        if self.writes.is_empty()
            && items
                .iter()
                .map(|item| &item.commit)
                .eq(state.items.iter().map(|item| &item.commit))
        {
            return Ok(());
        }
        let new_state = State {
            entries: self
                .entries
                .iter()
                .map(|(entry, _)| entry.clone())
                .collect(),
            items,
            ..state.clone()
        };
        let files = self
            .writes
            .iter()
            .map(|(file, bytes)| FileChange {
                file: file.clone(),
                old: self.guards[file].clone(),
                new: bytes.as_ref().map(|bytes| sha(bytes)),
            })
            .collect();
        let pending = Pending {
            state: new_state,
            recovery: Recovery {
                branch: branch.clone(),
                old_head: analysis.head.clone(),
                new_head: head,
                files,
            },
        };
        pending.create(repo)?;
        let locks = RootLocks::acquire(state, self.writes.keys()).and_then(|locks| {
            self.guard(home, repo, state, analysis)?;
            pending.backup(repo)?;
            Ok(locks)
        });
        let _locks = match locks {
            Ok(locks) => locks,
            Err(err) => {
                state::discard(repo).context("cannot discard the unused export recovery state")?;
                return Err(err);
            }
        };
        let paths = self
            .writes
            .keys()
            .map(|key| key.path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        (|| {
            self.write_files(state)?;
            let current = Queue::current(home, &pending.state)?;
            ensure!(
                current.matches(&pending.state)
                    && analyze::protected_matches(repo, &pending.state, &current)?,
                "the patch queue no longer matches the verified export"
            );
            pending.finish(repo, &analysis.head)
        })()
        .with_context(|| format!("could not finish export of {paths}"))
    }

    fn guard(&self, home: &Home, repo: &Repo, state: &State, analysis: &Analysis) -> Result<()> {
        (|| {
            for (key, expected) in &self.guards {
                ensure!(
                    &key.digest(state)? == expected,
                    "{} changed while preparing the export",
                    key.path
                );
            }
            let current = Queue::current(home, state)?;
            ensure!(
                current.matches(state) && analyze::protected_matches(repo, state, &current)?,
                "the profile or its patch queue changed while preparing the export"
            );
            Ok(())
        })()
        .coded(details("dev.vendor_changed", &state.profile))?;
        // Another export may have changed the other branches' patches
        // since the plan was made.
        self.check_manifests(state)?;
        if repo.head()? != analysis.head || repo.branch()? != analysis.branch {
            return Err(anyhow!("HEAD changed while preparing the export")
                .coded(details("dev.history", &state.profile)));
        }
        if repo.status()?.0 {
            return Err(
                anyhow!("the dev tree became dirty while preparing the export")
                    .coded(details("dev.dirty", &state.profile)),
            );
        }
        Ok(())
    }

    fn rewrite(
        &self,
        repo: &Repo,
        state: &State,
        analysis: &Analysis,
        scratch: &Scratch,
    ) -> Result<(Vec<Item>, String)> {
        let mut parent = state.base.clone();
        let mut items = Vec::new();
        for (step, item) in self.steps.iter().zip(&analysis.commits) {
            let commit = &item.commit;
            let sha = if step.rewrite.is_some() || commit.parents[0] != parent {
                let mut message = repo.message(&commit.sha)?;
                if let Some(path) = &step.rewrite {
                    message.text = edit_trailer(&message.text, commit.trailers[0].0, Some(path))?;
                }
                repo.commit(scratch, &parent, &commit.tree, &message)?
            } else {
                commit.sha.clone()
            };
            parent.clone_from(&sha);
            items.push(Item {
                commit: sha,
                kind: step.kind.clone(),
            });
        }
        Ok((items, parent))
    }

    fn write_files(&self, state: &State) -> Result<()> {
        for (key, bytes) in &self.writes {
            if let Some(bytes) = bytes {
                replace(&key.output(state)?, bytes)?;
            }
        }
        for (key, bytes) in &self.writes {
            if bytes.is_none() {
                let target = key.output(state)?;
                fs::remove_file(&target)
                    .with_context(|| format!("cannot delete {}", target.display()))?;
            }
        }
        Ok(())
    }
}

struct Numbers {
    renumber: bool,
    per_owner: BTreeMap<String, u32>,
    per_directory: BTreeMap<PathBuf, u32>,
}

impl Numbers {
    fn next(&mut self, owner: &str, dir: &Path) -> Result<u32> {
        let counter = if self.renumber {
            self.per_owner.entry(owner.to_string()).or_default()
        } else {
            use std::collections::btree_map::Entry;
            match self.per_directory.entry(dir.to_path_buf()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(highest_number(dir)?),
            }
        };
        *counter = counter
            .checked_add(1)
            .filter(|number| i32::try_from(*number).is_ok())
            .context("patch number is too large for git format-patch")?;
        Ok(*counter)
    }
}

fn highest_number(dir: &Path) -> Result<u32> {
    match dir.read_dir() {
        Ok(entries) => {
            let mut highest = 0;
            for entry in entries {
                let name = entry?.file_name();
                if let Some((prefix, _)) = name.to_str().and_then(|name| name.split_once('-'))
                    && !prefix.is_empty()
                    && prefix.bytes().all(|byte| byte.is_ascii_digit())
                {
                    highest = highest.max(prefix.parse()?);
                }
            }
            Ok(highest)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", dir.display())),
    }
}

fn relative_patch<'a>(id: &str, display: &'a str) -> Result<&'a str> {
    display
        .strip_prefix(id)
        .and_then(|path| path.strip_prefix('/'))
        .with_context(|| format!("patch {display} is outside feature {id}"))
}

fn patch_parent(display: &str) -> Result<PathBuf> {
    Path::new(display)
        .parent()
        .map(Path::to_path_buf)
        .with_context(|| format!("patch {display} has no parent directory"))
}

#[cfg(test)]
mod destination_tests {
    use super::*;

    fn state(selected: &[&str]) -> State {
        State {
            schema_version: SCHEMA_VERSION,
            profile: "demo".to_string(),
            source: "s".to_string(),
            branch: "b".to_string(),
            kernel_dir: ".".to_string(),
            tag: "t".to_string(),
            base: "0".repeat(40),
            vendor_dir: PathBuf::from("/work/acme"),
            vendor: "acme".to_string(),
            project_root: PathBuf::from("/work/project"),
            lunar_version: "0".to_string(),
            owners: selected.iter().map(|s| (*s).to_string()).collect(),
            selected: selected.iter().map(|s| (*s).to_string()).collect(),
            entries: Vec::new(),
            items: Vec::new(),
        }
    }

    fn plan(writes: &[(bool, &str)]) -> Plan {
        Plan {
            report: ExportReport {
                schema_version: SCHEMA_VERSION,
                profile: "demo".to_string(),
                dry_run: false,
                written: Vec::new(),
                added: Vec::new(),
                removed: Vec::new(),
                renamed: Vec::new(),
                unchanged: 0,
                other_branches: Vec::new(),
                commits_rewritten: 0,
            },
            entries: Vec::new(),
            steps: Vec::new(),
            guards: BTreeMap::new(),
            writes: writes
                .iter()
                .map(|(project, path)| {
                    (
                        FileKey {
                            project: *project,
                            path: (*path).to_string(),
                        },
                        None,
                    )
                })
                .collect(),
            features: Vec::new(),
        }
    }

    #[test]
    fn an_export_writes_only_below_the_selected_features_of_its_repository() {
        let state = state(&["feature:acme/drv/x", "profile"]);
        plan(&[
            (false, "acme/drv/x/patches/b/0001-a.patch"),
            (true, "patches/p.patch"),
        ])
        .check_destinations(&state)
        .unwrap();
        for path in [
            "lunar_info/patches/b/0001-a.patch",
            "acme/drv/xy/patches/b/0001-a.patch",
            "vendor.toml",
        ] {
            let err = plan(&[(false, path)])
                .check_destinations(&state)
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("outside the selected features of repository acme"),
                "{path}: {err:#}"
            );
        }
    }
}
