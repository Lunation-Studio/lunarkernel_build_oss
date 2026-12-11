use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::build::feature;
use crate::build::show;
use crate::build::vendor::VendorInput;
use crate::config::{Project, Source};
use crate::infra::error::ErrorExt as _;
use crate::infra::home::Home;

use super::details;
use super::repo::Scratch;
use super::state::{Entry, State, sha, valid_path};

pub(super) struct Queue {
    pub(super) source: Source,
    pub(super) tag: Option<String>,
    pub(super) owners: Vec<String>,
    pub(super) selected: Vec<String>,
    pub(super) patches: Vec<Patch>,
    pub(super) features: BTreeMap<String, Feature>,
    pub(super) remove_protected: bool,
    /// The owners (`feature:<id>`) of the planned features of other
    /// repositories than the session's: their patches are read at their
    /// locked commits, never from the session's tree.
    pub(super) foreign: BTreeSet<String>,
    /// Where the patches of other repositories' features were staged from
    /// their locked commits, kept until the queue is applied.
    _staged: Option<Scratch>,
}

pub(super) struct Patch {
    pub(super) entry: Entry,
    pub(super) file: PathBuf,
    pub(super) bytes: Vec<u8>,
}

pub(super) struct Feature {
    pub(super) key: String,
    pub(super) lists: BTreeMap<String, Vec<String>>,
}

impl Queue {
    pub(super) fn resolve(
        project: &Project,
        home: &Home,
        profile: &str,
        repository: &str,
        vendor: &Path,
        named: &[String],
    ) -> Result<Self> {
        let mut queue = None;
        let input = VendorInput::locked().with_tree(repository, vendor.to_path_buf());
        show::resolve_with(project, home, profile, &input, &mut |inspect| {
            let source = inspect.source;
            if source.layout.kernel_dir != "." {
                return Err(anyhow!(
                    "source {} has kernel_dir {:?}; lunar dev needs \".\"",
                    source.id,
                    source.layout.kernel_dir
                )
                .coded(details("cli.argument_invalid", profile)));
            }
            let planned = inspect
                .resolved
                .map_or(&[][..], |resolved| resolved.planned.as_slice());
            let mut features = BTreeMap::new();
            let mut owners = Vec::new();
            // The session edits and exports the features of its own
            // repository; another repository's patches are read at its
            // locked commit, applied and never exported.
            let own = |id: &str| {
                inspect
                    .index
                    .is_none_or(|index| index.repository_of(id) == repository)
            };
            let mut foreign = Vec::new();
            let mut foreign_owners = BTreeSet::new();
            for feature in planned {
                let id = &feature.spec.name;
                if !own(id) {
                    foreign_owners.insert(format!("feature:{id}"));
                    let list = feature
                        .spec
                        .patches
                        .get(&source.id)
                        .or_else(|| feature.spec.patches.get(&source.kmi.branch));
                    if list.is_some_and(|list| !list.is_empty()) {
                        foreign.push(id.clone());
                    }
                }
                let lists = feature.spec.patches.clone();
                let key = if lists.contains_key(&source.id) {
                    &source.id
                } else {
                    &source.kmi.branch
                };
                features.insert(
                    id.clone(),
                    Feature {
                        key: key.clone(),
                        lists,
                    },
                );
                owners.push(format!("feature:{id}"));
            }
            if !inspect.profile.patches.is_empty() {
                owners.push("profile".to_string());
            }
            let mut requested = BTreeSet::new();
            for name in named {
                let ids = inspect
                    .index
                    .and_then(|index| index.ids_of(name))
                    .unwrap_or_default();
                if ids.is_empty() || ids.iter().any(|id| !features.contains_key(id) || !own(id)) {
                    return Err(anyhow!(
                        "{name:?} does not resolve to planned features of {profile}"
                    )
                    .coded(details("cli.argument_invalid", profile)));
                }
                requested.extend(ids.into_iter().map(|id| format!("feature:{id}")));
            }
            let selected = owners
                .iter()
                .filter(|owner| named.is_empty() || requested.contains(*owner))
                .filter(|owner| owner.strip_prefix("feature:").is_none_or(own))
                .cloned()
                .collect();
            let mut patches = Vec::new();
            let mut paths = BTreeSet::new();
            // The session's own repository is read in place; the
            // features of the others with patches are staged from their
            // locked commits, read-only.
            let (view, staged) = match inspect.index {
                Some(index) if !foreign.is_empty() => {
                    let scratch = Scratch::new(&home.tmp_dir()?)?;
                    let staged = crate::build::vendor::stage(
                        project,
                        home,
                        &input,
                        index,
                        &foreign,
                        &scratch.join("staged"),
                    )?;
                    let repos = staged
                        .view
                        .repos()
                        .iter()
                        .cloned()
                        .map(|mut repo| {
                            if repo.id == repository {
                                repo.dir = vendor.to_path_buf();
                            }
                            repo
                        })
                        .collect();
                    (crate::build::staged::StagedView::new(repos), Some(scratch))
                }
                _ => (
                    crate::build::staged::StagedView::single(vendor, Vec::new()),
                    None,
                ),
            };
            for spec in
                feature::patch_queue(planned, &view, source, inspect.profile, &project.root)?
            {
                if !valid_path(&spec.display) || !paths.insert(spec.display.clone()) {
                    return Err(anyhow!(
                        "invalid or duplicate patch path {:?} in {profile}",
                        spec.display
                    )
                    .coded(details("cli.argument_invalid", profile)));
                }
                let bytes = fs::read(&spec.path)
                    .with_context(|| format!("cannot read {}", spec.path.display()))?;
                let list_key = spec
                    .origin
                    .strip_prefix("feature:")
                    .map(|id| features[id].key.clone());
                patches.push(Patch {
                    entry: Entry {
                        origin: spec.origin,
                        path: spec.display,
                        sha256: sha(&bytes),
                        list_key,
                    },
                    file: spec.path,
                    bytes,
                });
            }
            queue = Some(Self {
                source: source.clone(),
                tag: (inspect.profile.tag != "latest").then(|| inspect.profile.tag.clone()),
                owners,
                selected,
                patches,
                features,
                remove_protected: project.config.policy.remove_protected_exports,
                foreign: foreign_owners,
                _staged: staged,
            });
            Ok(())
        })?;
        Ok(queue.expect("profile resolution inspected the queue"))
    }

    pub(super) fn current(home: &Home, state: &State) -> Result<Self> {
        let project = Project::load(&state.project_root)?;
        Self::resolve(
            &project,
            home,
            &state.profile,
            &state.vendor,
            &state.vendor_dir,
            &[],
        )
    }

    pub(super) fn matches(&self, state: &State) -> bool {
        self.source.id == state.source
            && self.source.kmi.branch == state.branch
            && self.source.layout.kernel_dir == state.kernel_dir
            && self.tag.as_ref().is_none_or(|tag| tag == &state.tag)
            && self.owners == state.owners
            && self
                .patches
                .iter()
                .map(|patch| &patch.entry)
                .eq(&state.entries)
    }
}
