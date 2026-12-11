use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Result, anyhow};

use crate::infra::error::ErrorExt as _;
use crate::infra::home::Home;
use crate::infra::progress;

use super::queue::Queue;
use super::repo::{BASE_TAG, Commit, Repo, Scratch, Trailer, edit_trailer};
use super::state::{Base, BaseContents, ItemKind, State};
use super::{
    Change, CommitReport, CommitState, OtherBranches, Problem, SCHEMA_VERSION, StatusReport,
    details,
};

pub(super) struct Analysis {
    pub(super) queue: Option<Queue>,
    pub(super) head: String,
    pub(super) branch: Option<String>,
    pub(super) commits: Vec<Analyzed>,
    pub(super) report: StatusReport,
}

pub(super) struct Analyzed {
    pub(super) commit: Commit,
    pub(super) kind: Kind,
    pub(super) state: CommitState,
}

pub(super) enum Kind {
    Patch(usize),
    New(String),
    Base(Base),
}

impl Kind {
    pub(super) fn interval(&self, state: &State) -> (usize, usize) {
        let rank = match self {
            Self::Patch(entry) => state.rank(&state.entries[*entry].origin),
            Self::New(owner) => state.rank(owner),
            Self::Base(base) => return state.interval(base),
        }
        .expect("known commit owner");
        (rank, rank)
    }
}

/// Collects the problems of the dev tree. An error means that a Git command or a
/// file read failed, not that the history has a problem.
pub(super) fn analyze(home: &Home, repo: &Repo, state: &State, renumber: bool) -> Result<Analysis> {
    let (dirty, untracked) = repo.status()?;
    let mut problems = Vec::new();
    if dirty {
        problems.push(Problem::new(
            "dev.dirty",
            "the dev tree has tracked changes or an unfinished git operation",
        ));
    }
    if !untracked.is_empty() {
        progress::warn("the dev tree has untracked files, which export does not include");
    }
    let hidden = repo.hidden()?;
    if !hidden.is_empty() {
        problems.push(
            Problem::new(
                "dev.dirty",
                format!(
                    "{} tracked files are marked assume-unchanged or skip-worktree, which hides \
                     their changes: {}{}",
                    hidden.len(),
                    hidden[..hidden.len().min(5)].join(", "),
                    if hidden.len() > 5 { ", ..." } else { "" }
                ),
            )
            .with_hint(
                "clear the marks with `git update-index --no-assume-unchanged --no-skip-worktree <file>`"
                    .to_string(),
            ),
        );
    }
    let branch = repo.branch()?;
    let head = repo.head()?;
    if branch.is_none() {
        problems.push(Problem::new("dev.history", "HEAD is detached"));
    }
    let base_tag = repo.optional(&[
        "rev-parse",
        "--verify",
        "-q",
        &format!("{BASE_TAG}^{{commit}}"),
    ])?;
    if base_tag.as_deref() != Some(&state.base) {
        problems.push(Problem::new(
            "dev.history",
            format!("lunar-base does not point to the saved base {}", state.base),
        ));
    }
    let base_exists = repo
        .optional(&[
            "rev-parse",
            "--verify",
            "-q",
            &format!("{}^{{commit}}", state.base),
        ])?
        .is_some();
    let usable = base_exists && repo.ancestor(&state.base, &head)?;
    if !usable {
        problems.push(Problem::new(
            "dev.history",
            "the saved lunar-base is not an ancestor of HEAD",
        ));
    } else if let Some(tag) = &base_tag
        && tag != &state.base
        && !repo.ancestor(tag, &head)?
    {
        problems.push(Problem::new(
            "dev.history",
            "lunar-base is not an ancestor of HEAD",
        ));
    }

    let current = Queue::current(home, state).and_then(|queue| {
        if !queue.matches(state) || usable && !protected_matches(repo, state, &queue)? {
            return Err(anyhow!(
                "the profile or its patch queue differs from the saved state"
            ));
        }
        Ok(queue)
    });
    let (commits, removed, other_branches) = if usable {
        let commits = Commit::log(repo, &format!("{}..{head}", state.base), true)?;
        let mut walk = Walk::new(repo, state, current.as_ref().ok(), renumber, &mut problems)?;
        let commits = walk.commits(commits)?;
        let removed = walk.removed();
        let touched = commits
            .iter()
            .filter_map(|commit| match (&commit.kind, commit.state) {
                (Kind::Patch(index), CommitState::Modified) => {
                    Some(state.entries[*index].origin.as_str())
                }
                (Kind::New(owner), _) => Some(owner.as_str()),
                _ => None,
            })
            .chain(removed.iter().map(|patch| patch.owner.as_str()))
            .collect();
        let other = current.as_ref().map_or_else(
            |_| Vec::new(),
            |queue| other_branches(state, queue, &touched),
        );
        (commits, removed, other)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let queue = match current {
        Ok(queue) => Some(queue),
        Err(err) => {
            problems.push(Problem::new(
                "dev.vendor_changed",
                format!("cannot use the current patch queue: {err:#}"),
            ));
            None
        }
    };
    let report = StatusReport {
        schema_version: SCHEMA_VERSION,
        profile: state.profile.clone(),
        source: state.source.clone(),
        tag: state.tag.clone(),
        base: state.base.clone(),
        tree: repo.dir.clone(),
        vendor_dir: state.vendor_dir.clone(),
        dirty,
        untracked,
        commits: commits.iter().map(|commit| commit.report(state)).collect(),
        removed,
        other_branches,
        problems,
    };
    Ok(Analysis {
        queue,
        head,
        branch,
        commits,
        report,
    })
}

pub(super) fn protected_matches(repo: &Repo, state: &State, queue: &Queue) -> Result<bool> {
    let prior = state.items.first().and_then(|item| match &item.kind {
        ItemKind::Base {
            base:
                Base {
                    contents: BaseContents::Delete { deleted },
                    ..
                },
        } => Some(deleted),
        _ => None,
    });
    if !queue.remove_protected {
        return Ok(prior.is_none());
    }
    let Some(prior) = prior else { return Ok(false) };
    let files = &queue.source.layout.protected_exports;
    if files.is_empty() {
        return Ok(prior.is_empty());
    }
    let mut args = vec!["ls-tree", "-z", "--name-only", &state.base, "--"];
    args.extend(files.iter().map(String::as_str));
    let found = repo.bytes(&args)?;
    let found: BTreeSet<&[u8]> = found.split(|byte| *byte == 0).collect();
    let mut seen = BTreeSet::new();
    Ok(files
        .iter()
        .filter(|file| found.contains(file.as_bytes()) && seen.insert(*file))
        .eq(prior))
}

pub(super) fn other_branches(
    state: &State,
    queue: &Queue,
    touched: &BTreeSet<&str>,
) -> Vec<OtherBranches> {
    state
        .owners
        .iter()
        .filter(|owner| touched.contains(owner.as_str()))
        .filter_map(|owner| {
            let feature = &queue.features[owner.strip_prefix("feature:")?];
            let branches: Vec<String> = feature
                .lists
                .keys()
                .filter(|key| **key != feature.key)
                .cloned()
                .collect();
            (!branches.is_empty()).then(|| OtherBranches {
                owner: owner.clone(),
                branches,
            })
        })
        .collect()
}

impl Analyzed {
    fn report(&self, state: &State) -> CommitReport {
        let (owner, path) = match &self.kind {
            Kind::Patch(entry) => {
                let entry = &state.entries[*entry];
                (entry.origin.clone(), Some(entry.path.clone()))
            }
            Kind::New(owner) => (owner.clone(), None),
            Kind::Base(base) => (format!("base:{}", base.id), None),
        };
        CommitReport {
            commit: self.commit.sha.clone(),
            subject: self.commit.subject.clone(),
            owner,
            path,
            state: self.state,
        }
    }
}

struct Walk<'a> {
    repo: &'a Repo,
    state: &'a State,
    queue: Option<&'a Queue>,
    renumber: bool,
    problems: &'a mut Vec<Problem>,
    entries: BTreeMap<&'a str, usize>,
    bases: BTreeMap<&'a str, (usize, &'a Base)>,
    seen_paths: BTreeSet<usize>,
    seen_bases: BTreeSet<String>,
    last_base: Option<usize>,
    last_entry: BTreeMap<String, usize>,
    last_new: BTreeMap<String, String>,
    last_rank: usize,
    scratch: Scratch,
}

impl<'a> Walk<'a> {
    fn new(
        repo: &'a Repo,
        state: &'a State,
        queue: Option<&'a Queue>,
        renumber: bool,
        problems: &'a mut Vec<Problem>,
    ) -> Result<Self> {
        let entries = state
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.path.as_str(), index))
            .collect();
        let bases = state
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match &item.kind {
                ItemKind::Base { base } => Some((base.id.as_str(), (index, base))),
                _ => None,
            })
            .collect();
        Ok(Self {
            repo,
            state,
            queue,
            renumber,
            problems,
            entries,
            bases,
            seen_paths: BTreeSet::new(),
            seen_bases: BTreeSet::new(),
            last_base: None,
            last_entry: BTreeMap::new(),
            last_new: BTreeMap::new(),
            last_rank: 0,
            scratch: Scratch::new(&repo.git_dir())?,
        })
    }

    fn commits(&mut self, commits: Vec<Commit>) -> Result<Vec<Analyzed>> {
        let prefix = commits
            .iter()
            .zip(&self.state.items)
            .take_while(|(commit, item)| commit.sha == item.commit)
            .count();
        let index = self.scratch.join("index");
        let mut previous_tree = self
            .repo
            .text(&["rev-parse", &format!("{}^{{tree}}", self.state.base)])?;
        let mut result = Vec::new();
        for (position, commit) in commits.into_iter().enumerate() {
            let kind = self.classify(&commit);
            self.validate_change(&commit, kind.as_ref(), &previous_tree)?;
            let replay = self.queue.is_some() && position >= prefix;
            if replay && position == prefix {
                let parent = commit
                    .parents
                    .first()
                    .map_or(&previous_tree, |parent| parent);
                self.repo.read_tree(&index, parent)?;
            }
            previous_tree.clone_from(&commit.tree);
            if let Some(kind) = kind {
                self.order(&commit, &kind);
                let mut change = match kind {
                    Kind::Patch(_) => CommitState::Unchanged,
                    Kind::New(_) => CommitState::New,
                    Kind::Base(_) => CommitState::Base,
                };
                if replay {
                    change = self.replay(&index, &commit, &kind)?;
                }
                result.push(Analyzed {
                    commit,
                    kind,
                    state: change,
                });
            } else if replay {
                self.repo.read_tree(&index, &commit.tree)?;
            }
        }
        for base in self.state.items.iter().filter_map(|item| match &item.kind {
            ItemKind::Base { base } => Some(base),
            _ => None,
        }) {
            if !self.seen_bases.contains(&base.id) {
                self.problems.push(Problem::new(
                    "dev.base_changed",
                    format!("base commit {} is missing", base.id),
                ));
            }
        }
        Ok(result)
    }

    fn classify(&mut self, commit: &Commit) -> Option<Kind> {
        let invalid = |message| Problem::new("dev.commit_invalid", message).at(&commit.sha);
        let [(trailer, value)] = commit.trailers.as_slice() else {
            self.problems.push(if commit.trailers.is_empty() {
                Problem::new(
                    "dev.unowned",
                    "commit has no Lunar-Patch, Lunar-Feature or Lunar-Base trailer",
                )
                .at(&commit.sha)
            } else {
                invalid("commit has more than one ownership trailer".to_string())
            });
            return None;
        };
        if value.is_empty() {
            self.problems
                .push(invalid(format!("{} has an empty value", trailer.key())));
            return None;
        }
        match trailer {
            Trailer::Patch => {
                let Some(&index) = self.entries.get(value.as_str()) else {
                    self.problems.push(invalid(format!(
                        "Lunar-Patch names an unknown path {value:?}"
                    )));
                    return None;
                };
                let entry = &self.state.entries[index];
                if !self.state.selected.contains(&entry.origin) {
                    self.problems.push(invalid(format!(
                        "patch {value} of {} belongs to a base run",
                        entry.origin
                    )));
                    return None;
                }
                if !self.seen_paths.insert(index) {
                    self.problems.push(invalid(format!(
                        "patch {value} is claimed by more than one commit"
                    )));
                }
                Some(Kind::Patch(index))
            }
            Trailer::Feature => {
                let owner = format!("feature:{value}");
                if !self.state.selected.contains(&owner) {
                    self.problems.push(invalid(format!(
                        "feature {value:?} is not selected in this dev tree"
                    )));
                    return None;
                }
                Some(Kind::New(owner))
            }
            Trailer::Base => {
                let Some(&(index, base)) = self.bases.get(value.as_str()) else {
                    self.problems.push(
                        Problem::new("dev.base_changed", format!("unknown base commit {value:?}"))
                            .at(&commit.sha),
                    );
                    return None;
                };
                if !self.seen_bases.insert(value.clone()) {
                    self.problems.push(
                        Problem::new(
                            "dev.base_changed",
                            format!("base commit {value} is duplicated"),
                        )
                        .at(&commit.sha),
                    );
                }
                if self.last_base.is_some_and(|last| index < last) {
                    self.problems.push(
                        Problem::new(
                            "dev.order",
                            format!("base commit {value} is out of its original order"),
                        )
                        .at(&commit.sha),
                    );
                }
                self.last_base = Some(index);
                Some(Kind::Base(base.clone()))
            }
        }
    }

    fn validate_change(
        &mut self,
        commit: &Commit,
        kind: Option<&Kind>,
        previous_tree: &str,
    ) -> Result<()> {
        if commit.parents.len() != 1 {
            self.problems.push(
                Problem::new("dev.commit_invalid", "commit must have exactly one parent")
                    .at(&commit.sha),
            );
        }
        if let Some(parent) = commit.parents.first() {
            let difference = self.repo.bytes(&[
                "diff-tree",
                "--no-commit-id",
                "-r",
                "--no-renames",
                "--name-only",
                "-z",
                parent,
                &commit.sha,
                "--",
                "lunar/",
            ])?;
            if !difference.is_empty() {
                let owner = match kind {
                    Some(Kind::Patch(index)) => {
                        self.state.entries[*index].origin.strip_prefix("feature:")
                    }
                    Some(Kind::New(owner)) => owner.strip_prefix("feature:"),
                    _ => None,
                }
                .unwrap_or("<feature>");
                let path = self.state.vendor_dir.join(owner);
                let message = format!(
                    "commit touches generated files below lunar/; edit the feature in {}",
                    path.display()
                );
                self.problems.push(
                    Problem::new("dev.commit_invalid", message)
                        .at(&commit.sha)
                        .with_hint(format!(
                            "edit the feature in {} and remove generated files from the commit",
                            path.display()
                        )),
                );
            }
            let empty_base = matches!(
                kind,
                Some(Kind::Base(Base {
                    contents: BaseContents::Delete { deleted },
                    ..
                })) if deleted.is_empty()
            );
            if commit.tree == previous_tree && commit.parents.len() == 1 && !empty_base {
                self.problems
                    .push(Problem::new("dev.commit_invalid", "commit is empty").at(&commit.sha));
            }
        }
        Ok(())
    }

    fn order(&mut self, commit: &Commit, kind: &Kind) {
        let (start, end) = kind.interval(self.state);
        if start < self.last_rank {
            let owner = &self.state.owners[self.last_rank - 1];
            self.problems.push(
                Problem::new(
                    "dev.order",
                    format!("commit comes after {owner}; move it before that owner"),
                )
                .at(&commit.sha),
            );
        }
        self.last_rank = self.last_rank.max(end);
        match kind {
            Kind::Patch(entry) => {
                let owner = &self.state.entries[*entry].origin;
                let feature = owner.starts_with("feature:");
                if self.renumber && feature {
                    return;
                }
                if let Some(new) = self.last_new.get(owner) {
                    self.problems.push(
                        Problem::new(
                            "dev.order",
                            format!(
                                "existing patch of {owner} comes after new commit {new}; move the \
                                 new commit after the last existing patch or use --renumber"
                            ),
                        )
                        .at(&commit.sha),
                    );
                }
                if self
                    .last_entry
                    .insert(owner.clone(), *entry)
                    .is_some_and(|last| *entry < last)
                {
                    let hint = if feature {
                        "restore their order or use --renumber"
                    } else {
                        "restore the order of the fixed patch list"
                    };
                    self.problems.push(
                        Problem::new(
                            "dev.order",
                            format!("existing patches of {owner} are reordered; {hint}"),
                        )
                        .at(&commit.sha),
                    );
                }
            }
            Kind::New(owner) if !self.renumber => {
                self.last_new.insert(owner.clone(), commit.sha.clone());
            }
            Kind::New(_) | Kind::Base(_) => (),
        }
    }

    fn replay(&mut self, index: &Path, commit: &Commit, kind: &Kind) -> Result<CommitState> {
        let queue = self.queue.expect("replay requires the current queue");
        let apply = |entry: usize| -> Result<bool> {
            let patch = self.scratch.write("patch", &queue.patches[entry].bytes)?;
            Ok(self.repo.apply(&patch, Some(index)).is_ok())
        };
        match kind {
            Kind::Patch(entry) => {
                let applies = apply(*entry)? && self.repo.write_tree(Some(index))? == commit.tree;
                if !applies {
                    self.repo.read_tree(index, &commit.tree)?;
                    return Ok(CommitState::Modified);
                }
                let patch = &queue.patches[*entry];
                let file = self.scratch.join("patch");
                let original =
                    imported_message(self.repo, &self.scratch, &file, &patch.entry.path)?;
                let message = self.repo.message(&commit.sha)?;
                let stripped = edit_trailer(&message.text, Trailer::Patch, None)?;
                Ok(if same_message(&stripped, &original) {
                    CommitState::Unchanged
                } else {
                    CommitState::Modified
                })
            }
            Kind::Base(base) => {
                let applies = match &base.contents {
                    BaseContents::Delete { deleted } => {
                        self.repo.delete(Some(index), deleted).is_ok()
                    }
                    BaseContents::Run { entries } => {
                        let mut applied = true;
                        for entry in entries {
                            if !apply(*entry)? {
                                applied = false;
                                break;
                            }
                        }
                        applied
                    }
                };
                if !applies || self.repo.write_tree(Some(index))? != commit.tree {
                    self.problems.push(
                        Problem::new(
                            "dev.base_changed",
                            format!("base commit {} does not reproduce its changes", base.id),
                        )
                        .at(&commit.sha),
                    );
                    self.repo.read_tree(index, &commit.tree)?;
                }
                Ok(CommitState::Base)
            }
            Kind::New(_) => {
                self.repo.read_tree(index, &commit.tree)?;
                Ok(CommitState::New)
            }
        }
    }

    fn removed(&mut self) -> Vec<Change> {
        let mut removed = Vec::new();
        for (index, entry) in self.state.entries.iter().enumerate() {
            if self.state.selected.contains(&entry.origin) && !self.seen_paths.contains(&index) {
                if entry.origin.starts_with("feature:") {
                    removed.push(Change {
                        owner: entry.origin.clone(),
                        path: entry.path.clone(),
                    });
                } else {
                    self.problems.push(Problem::new(
                        "dev.commit_invalid",
                        format!(
                            "cannot drop patch {} of {}; edit the profile or the feature instead",
                            entry.path, entry.origin
                        ),
                    ));
                }
            }
        }
        removed
    }
}

/// The message, without trailers of its own, that `lunar dev start` gives the
/// commit of the patch `file` shown as `display`.
pub(super) fn imported_message(
    repo: &Repo,
    scratch: &Scratch,
    file: &Path,
    display: &str,
) -> Result<Vec<u8>> {
    let message = repo.mail(scratch, file, display, "")?;
    let message = repo.add_trailer(scratch, &message.text, Trailer::Patch, display)?;
    edit_trailer(&message, Trailer::Patch, None)
}

/// Compares commit messages as patches keep them: trailing whitespace of
/// lines and trailing blank lines do not count.
pub(super) fn same_message(first: &[u8], second: &[u8]) -> bool {
    normalized(first) == normalized(second)
}

fn normalized(message: &[u8]) -> Vec<&[u8]> {
    let mut lines = message
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::trim_ascii_end)
        .collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

pub(super) fn refuse(state: &State, problems: &[Problem]) -> Result<()> {
    if let Some(first) = problems.first() {
        let mut guidance = details(first.code, &state.profile);
        if let Some(hint) = &first.hint {
            guidance = guidance.hint(hint);
        }
        let message = problems
            .iter()
            .map(|problem| format!("{}: {}", problem.code, problem.text()))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow!(message).coded(guidance));
    }
    Ok(())
}
