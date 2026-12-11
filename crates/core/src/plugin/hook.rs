// SPDX-License-Identifier: Apache-2.0
//! Build hooks, protocol v2: `hooks = ["plan", "configure", "embed"]` and
//! `data` of plugin.toml. Feature resolution runs `plan` and `configure`
//! here; the build runs `embed` through [`super::embed`].
//!
//! A hook runs the plugin's entry in bubblewrap without network, with the
//! plugin directory read-only and a throwaway run directory as the only
//! writable place. The context goes to the entry's stdin and to
//! `context.json` in the run directory; the entry writes `result.json`
//! there. lunar checks the result against the plugin's scope and fixed
//! limits before anything of it reaches the build.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use lunar_plugin_api::{
    HOOK_SCHEMA_VERSION, HookContext, HookData, HookExpect, HookFeature, HookGroup, HookKey,
    HookResult, Stage,
};
use serde::Serialize;

use crate::build::index::{VendorIndex, scope_vendors, vendor_path};
use crate::build::problem::codes;
use crate::build::vendor_manifest::RESERVED_TOP;
use crate::config::{LUNAR_VENDOR, Project};
use crate::infra::error::{ConfigError, location};
use crate::infra::home::Home;
use crate::infra::report::display_text;

use super::keys::{CheckedKeys, Registry};
use super::sandbox::{self, Bwrap};
use super::{Manifest, Origin, Permission, Plugin, v2};
pub use v2::{SANDBOX_PLUGIN_DIR, SANDBOX_RUN_DIR};

/// The most data files one hook call reads.
pub const MAX_DATA_FILES: usize = 256;
/// The largest data file a hook call reads.
pub const MAX_DATA_FILE: u64 = 1 << 20;
/// The most bytes of data files one hook call reads.
pub const MAX_DATA_TOTAL: u64 = 4 << 20;

/// The longest a data directory's name may be.
const MAX_DATA_NAME: usize = 64;

/// Whether `name` is a data directory's name: lower-case letters, digits,
/// `_` and `-`, starting with a letter, at most [`MAX_DATA_NAME`]
/// characters; one path part, so never `.` or `..`.
pub fn valid_data_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_DATA_NAME
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// The problems of `hooks` and `data` of `manifest`, one line each: the
/// rules that need nothing but the file.
pub fn manifest_problems(manifest: &Manifest) -> Vec<String> {
    let mut problems = Vec::new();
    for (i, stage) in manifest.hooks.iter().enumerate() {
        if manifest.hooks[..i].contains(stage) {
            problems.push(format!("hooks lists {stage} more than once"));
        }
    }
    if !manifest.hooks.is_empty() {
        if !manifest.runs() {
            problems.push("hooks needs an [entry]: a hook runs the plugin's entry".to_string());
        } else if manifest.permission != Permission::Sandbox {
            problems.push(format!(
                "permission {:?}: a plugin with hooks has permission \"sandbox\"; hooks run in the sandbox without network, never on the host",
                manifest.permission.as_str()
            ));
        }
    }
    for (i, name) in manifest.data.iter().enumerate() {
        if !valid_data_name(name) {
            problems.push(format!(
                "data entry {name:?} must be one directory name of lower-case letters, digits, '_' and '-', starting with a letter, at most {MAX_DATA_NAME} characters"
            ));
        } else if RESERVED_TOP.contains(&name.as_str()) {
            problems.push(format!(
                "data entry {name:?} is a directory lunar gives a meaning by name; pick another name"
            ));
        } else if manifest.data[..i].contains(name) {
            problems.push(format!("data lists {name} more than once"));
        }
    }
    if !manifest.data.is_empty() && manifest.hooks.is_empty() {
        problems
            .push("data needs hooks: only a plugin's hooks read its data directories".to_string());
    }
    problems
}

/// The error for a project's plugin whose `hooks` list `embed`: an embed
/// hook writes files into a vendor's kernel features, and the project owns
/// no kernel source.
pub fn no_project_embed(label: &std::path::Path, manifest: &Manifest) -> anyhow::Result<()> {
    if !manifest.hooks.contains(&Stage::Embed) {
        return Ok(());
    }
    Err(crate::infra::error::ConfigError::new(format!(
        "{}: hooks lists embed, which only a vendor's plugin may: an embed hook writes generated files into the vendor's own kernel features, and the project brings no kernel source",
        label.join(super::MANIFEST_FILE).display()
    ))
    .into())
}

/// What a plugin's hooks may see and change (the scope rule): a vendor's
/// plugin sees the features and data of its own vendor and of every
/// vendor that requires it directly, writes options only of those, and
/// selects downwards only, features of its own vendor or of a vendor it
/// requires. The project's plugins see and select everything.
///
/// A vendor without features has neither features nor data of its own:
/// its plugins see the loaded vendors that require it directly
/// (`{ id, features = false }`) and select features of the loaded vendors
/// it requires, with or without `optional`.
///
/// The vendors of every repository with features count: lunar.lock
/// records those of another repository than the plugin's own on its row
/// ([`lock_scope`]), and a plugin acts on them only as recorded
/// ([`unrecorded_scope`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The vendor that brings the plugin; `None` for the project's.
    pub owner: Option<String>,
    /// The vendors whose features and data the plugin sees; `None`: all.
    pub vendors: Option<Vec<String>>,
    /// The vendors whose features the plugin's hooks may select; `None`:
    /// all.
    pub selects: Option<Vec<String>>,
    /// Whether the owner is a vendor without features: its hooks get the
    /// module groups of their scope only and may not declare modules
    /// expected not to load.
    pub without_features: bool,
}

impl Scope {
    /// The scope of `plugin` in the vendors of `index`.
    pub fn of(index: &VendorIndex, plugin: &Plugin) -> Scope {
        match &plugin.origin {
            Origin::Vendor { owner, .. } => Scope::of_vendor(index, owner),
            Origin::Project => Scope {
                owner: None,
                vendors: None,
                selects: None,
                without_features: false,
            },
            // A global plugin acts on no vendor of any project.
            Origin::Global { .. } => Scope {
                owner: None,
                vendors: Some(Vec::new()),
                selects: Some(Vec::new()),
                without_features: true,
            },
        }
    }

    /// The scope of a plugin of the vendor `owner`.
    pub fn of_vendor(index: &VendorIndex, owner: &str) -> Scope {
        if let Some(found) = index.featureless_by_id(owner) {
            let mut vendors = vec![owner.to_string()];
            vendors.extend(
                crate::build::vendor_graph::requirers(index, owner)
                    .into_iter()
                    .map(str::to_string),
            );
            let selects = found
                .manifest
                .required()
                .filter(|id| index.vendor_by_id(id).is_some())
                .map(str::to_string)
                .collect();
            return Scope {
                owner: Some(owner.to_string()),
                vendors: Some(vendors),
                selects: Some(selects),
                without_features: true,
            };
        }
        let mut vendors: Vec<String> = scope_vendors(&index.vendors, owner)
            .into_iter()
            .map(|v| v.id().to_string())
            .collect();
        if !vendors.iter().any(|v| v == owner) {
            vendors.insert(0, owner.to_string());
        }
        let mut selects = vec![owner.to_string()];
        if let Some(found) = index.vendor_by_id(owner) {
            selects.extend(found.manifest.required().map(str::to_string));
        }
        Scope {
            owner: Some(owner.to_string()),
            vendors: Some(vendors),
            selects: Some(selects),
            without_features: false,
        }
    }

    /// The vendors with features of `index` whose features and data the
    /// plugin sees: every one for a scope of all.
    pub fn seen_in(&self, index: &VendorIndex) -> Vec<String> {
        every_or(&self.vendors, index)
    }

    /// The vendors with features of `index` whose features the plugin's
    /// hooks may select: every one for a scope of all.
    pub fn selects_in(&self, index: &VendorIndex) -> Vec<String> {
        every_or(&self.selects, index)
    }

    /// Whether the plugin sees the features and data of vendor `vendor`.
    pub fn sees(&self, vendor: &str) -> bool {
        self.vendors
            .as_ref()
            .is_none_or(|vendors| vendors.iter().any(|v| v == vendor))
    }

    /// Whether the plugin sees feature `id` of `index`.
    pub fn sees_feature(&self, index: &VendorIndex, id: &str) -> bool {
        self.sees(index.vendor_of(id))
    }

    /// Whether the plugin may select feature `id` of `index`: downwards
    /// only for a vendor's plugin.
    pub fn may_select(&self, index: &VendorIndex, id: &str) -> bool {
        let vendor = index.vendor_of(id);
        self.selects
            .as_ref()
            .is_none_or(|selects| selects.iter().any(|v| v == vendor))
    }

    /// Whether the plugin gets the module group of vendor `vendor` of
    /// `index` ([`HookGroup::vendor`]): a plugin of a vendor without
    /// features those of the vendors it sees only. Any other plugin gets
    /// those of its own repository and of the source repository vendors,
    /// as with lunar's repository alone, and a group of another repository
    /// with features only when it sees the group's vendor.
    pub fn sees_group(&self, index: &VendorIndex, vendor: &str) -> bool {
        if self.without_features || self.sees(vendor) {
            return self.sees(vendor);
        }
        let Some(repo) = index
            .parts()
            .iter()
            .find(|part| part.vendors.iter().any(|v| v == vendor))
            .map(|part| part.repo.as_str())
        else {
            return true;
        };
        self.owner
            .as_deref()
            .is_none_or(|owner| index.repository_of_vendor(owner) == repo)
    }

    /// Whether the plugin's hooks act on no vendor: it belongs to a vendor
    /// without features that no loaded vendor requires.
    pub fn acts_on_no_vendor(&self) -> bool {
        self.without_features
            && self
                .vendors
                .as_ref()
                .is_some_and(|vendors| vendors.iter().all(|v| Some(v) == self.owner.as_ref()))
    }
}

/// Whether `plugin` is the plugin that feature `id` of `index` names: the
/// plugin of that name that the feature's own vendor declares, at its
/// directory, or a project plugin of that name, which overrides it.
pub fn drives(index: &VendorIndex, plugin: &Plugin, id: &str) -> bool {
    match &plugin.origin {
        Origin::Project => crate::build::binding::names(index, id, &plugin.name, None, ""),
        Origin::Vendor { owner, path, .. } => {
            crate::build::binding::names(index, id, &plugin.name, Some(owner), path)
        }
        Origin::Global { .. } => false,
    }
}

/// Why `plugin`'s hooks may not select feature `id` of `index` or set its
/// options (`acts`: `selects` or `sets options of`), or `None` when they
/// may: a feature that names a plugin only by that plugin ([`drives`]); a
/// feature that names none by the project's plugins and those of the
/// vendors without features, never by a plugin of a vendor with features,
/// which acts only on the features that name it.
pub fn binding_problem(
    index: &VendorIndex,
    plugin: &Plugin,
    id: &str,
    acts: &str,
) -> Option<String> {
    match index.plugin_of(id) {
        Some(bound) => (!drives(index, plugin, id))
            .then(|| format!("it {acts} {id}, which names plugin {bound}")),
        None => match &plugin.origin {
            Origin::Project => None,
            Origin::Global { .. } => Some(format!(
                "it {acts} {id}, but a global plugin acts on no vendor"
            )),
            Origin::Vendor { owner, .. } if index.featureless_by_id(owner).is_some() => None,
            Origin::Vendor { owner, path, .. } => {
                // The feature's own vendor declares this very plugin: the
                // feature would name it in a vendor of this lunar.
                let own = index.vendor_of(id) == owner
                    && index
                        .declared_plugin(owner, &plugin.name)
                        .is_some_and(|declared| declared.path == *path);
                let older = if own {
                    " (a vendor older than this lunar: update the vendor and lock it again)"
                } else {
                    ""
                };
                Some(format!(
                    "it {acts} {id}, which names no plugin; a vendor's plugin selects and configures only features that name it{older}"
                ))
            }
        },
    }
}

/// The features of `index` that name `plugin` and that it drives
/// ([`drives`]) within `scope`, sorted: `targets` of its hook context.
pub fn targets_of(index: &VendorIndex, plugin: &Plugin, scope: &Scope) -> Vec<String> {
    index
        .bound_to(&plugin.name)
        .filter(|id| drives(index, plugin, id) && scope.sees_feature(index, id))
        .map(str::to_string)
        .collect()
}

/// The note for `plugin`, a plugin with hooks of a vendor without features
/// that no loaded vendor of `index` requires: its hooks do not run.
pub fn acts_on_no_vendor(index: &VendorIndex, plugin: &Plugin) -> Option<String> {
    if plugin.manifest.hooks.is_empty() {
        return None;
    }
    let scope = Scope::of(index, plugin);
    if !scope.acts_on_no_vendor() {
        return None;
    }
    Some(format!(
        "plugin {} ({}) acts on no vendor: no loaded vendor requires {}; its hooks do not run",
        plugin.name,
        plugin.origin.label(),
        scope.owner.as_deref().unwrap_or_default()
    ))
}

/// The vendors `list` of a scope, or every vendor with features of
/// `index` for `None`: a scope of all never reads as one of none.
fn every_or(list: &Option<Vec<String>>, index: &VendorIndex) -> Vec<String> {
    match list {
        Some(list) => list.clone(),
        None => index.vendors.iter().map(|v| v.id().to_string()).collect(),
    }
}

/// The vendors of another repository that a plugin of vendor `owner` with
/// `manifest` acts on, sorted: the scope that lunar.lock records on its
/// row. Hooks that run act on the vendors they see and those they may
/// select; keys (or a `table`) on the vendors they may select. Only the
/// vendors with features of `index` count, and of those only the vendors
/// outside `owner`'s repository: all of them for a vendor without
/// features, which has no repository with features of its own, and for a
/// vendor of a repository with features the vendors of every other one
/// (lunar's included). A plugin of lunar's repository in a project
/// without another repository with features records none.
pub fn lock_scope(index: &VendorIndex, owner: &str, manifest: &Manifest) -> Vec<String> {
    let own = index
        .featureless_by_id(owner)
        .is_none()
        .then(|| index.repository_of_vendor(owner));
    let mut found = std::collections::BTreeSet::new();
    if !manifest.hooks.is_empty() {
        let scope = Scope::of_vendor(index, owner);
        if !scope.acts_on_no_vendor() {
            found.extend(scope.seen_in(index));
            found.extend(scope.selects_in(index));
        }
    }
    if (!manifest.keys.is_empty() || manifest.table.is_some())
        && let Some(manifest) = index.manifest_of(owner)
    {
        found.extend(manifest.hard_required().map(str::to_string));
    }
    found
        .into_iter()
        .filter(|id| {
            index.vendor_by_id(id).is_some() && Some(index.repository_of_vendor(id)) != own
        })
        .collect()
}

/// What a run checks the scope across repositories of a vendor plugin
/// against ([`Approvals::problem`]): the command's lunar.lock, and the
/// repository of each vendor at the commits it locks
/// ([`crate::build::vendor_graph::owners_at`]). Both are read only when a
/// plugin first acts on another repository, and the repositories once per
/// command for an index that a project bound to its lock
/// ([`VendorIndex::lock_context`]): a project of lunar's repository alone
/// reads neither.
pub struct Approvals<'a> {
    project: &'a Project,
    index: &'a VendorIndex,
    /// Where the repositories of the vendors are read without the index's
    /// binding.
    home: Option<&'a Home>,
    /// The lock the caller gave, if any: the index's binding is then not
    /// used.
    given: Option<&'a crate::config::lock::Lock>,
    lock: std::cell::OnceCell<std::borrow::Cow<'a, crate::config::lock::Lock>>,
    owners: std::cell::OnceCell<std::result::Result<crate::config::trust::OwnerMap, String>>,
}

impl<'a> Approvals<'a> {
    /// The approvals of a run of `project` from `index`, with the lock that
    /// the index is bound to (read once for the command), or lunar.lock
    /// as it is now for an index without one; `home` reads the
    /// repositories of the vendors when the index has no binding.
    pub fn new(project: &'a Project, index: &'a VendorIndex, home: Option<&'a Home>) -> Self {
        Approvals {
            project,
            index,
            home,
            given: None,
            lock: std::cell::OnceCell::new(),
            owners: std::cell::OnceCell::new(),
        }
    }

    /// [`Approvals::new`] with the command's lock `lock`.
    pub fn with_lock(
        project: &'a Project,
        index: &'a VendorIndex,
        home: &'a Home,
        lock: &'a crate::config::lock::Lock,
    ) -> Self {
        Approvals {
            given: Some(lock),
            ..Approvals::new(project, index, Some(home))
        }
    }

    /// The lock of the run.
    pub fn lock(&self) -> Result<&crate::config::lock::Lock> {
        if let Some(lock) = self.lock.get() {
            return Ok(lock);
        }
        let lock = match (self.given, self.index.lock_context()) {
            (Some(lock), _) => std::borrow::Cow::Borrowed(lock),
            (None, Some(context)) => std::borrow::Cow::Borrowed(context.lock(self.project)?),
            (None, None) => {
                std::borrow::Cow::Owned(crate::config::lock::Lock::load(&self.project.root)?)
            }
        };
        Ok(self.lock.get_or_init(|| lock))
    }

    /// The repository of each vendor at the commits of the run's lock.
    fn owners(&self) -> std::result::Result<&crate::config::trust::OwnerMap, String> {
        if self.given.is_none()
            && let Some(context) = self.index.lock_context()
        {
            return context.owners(self.project).as_ref().map_err(Clone::clone);
        }
        self.owners
            .get_or_init(|| {
                let home = self.home.ok_or_else(|| {
                    "this command has no lunar home to read the locked commits with".to_string()
                })?;
                let tmp = home.tmp_dir().map_err(|err| format!("{err:#}"))?;
                let lock = self.lock().map_err(|err| format!("{err:#}"))?;
                Ok(crate::build::vendor_graph::owners_at(
                    self.project,
                    &tmp,
                    lock,
                ))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Whether the project may have another repository with features than
    /// lunar's: the index has one, or lunar.toml has a locked entry
    /// without `ref` that the index does not hold as a vendor without
    /// features (whose kind could not be read, say). Only then can a
    /// vendor move between repositories.
    fn other_repositories(&self, lock: &crate::config::lock::Lock) -> bool {
        self.index.parts().iter().any(|part| !part.is_main())
            || self.project.config.single_vendors().iter().any(|entry| {
                entry.id != LUNAR_VENDOR
                    && lock.vendor(&entry.id).is_some()
                    && self.index.featureless_by_id(&entry.id).is_none()
            })
    }

    /// Why the vendor plugin `plugin` may not act as the index has it
    /// ([`Approvals::problem`]); `None` for a project's plugin.
    pub fn of_plugin(&self, plugin: &Plugin) -> Option<String> {
        let Origin::Vendor { id, owner, url, .. } = &plugin.origin else {
            return None;
        };
        self.problem(&plugin.name, id, url, owner, &plugin.manifest)
    }

    /// Why the plugin `name` with `manifest`, which vendor `owner` of the
    /// lunar.toml entry `entry` (at `url`) declares, may not act as the
    /// index has it: it acts on vendors of another repository
    /// ([`lock_scope`]), and lunar.lock has no row of that name from that
    /// entry at that URL, the row does not record each of those vendors,
    /// or one of them belongs to another repository now than at the
    /// commits the lock locks, or that cannot be read. A narrower scope
    /// than the row's is fine (an optional vendor that requires it is not
    /// loaded, say). `None` when it may, and for a plugin that acts on no
    /// other repository, for which nothing is read.
    pub fn problem(
        &self,
        name: &str,
        entry: &str,
        url: &str,
        owner: &str,
        manifest: &Manifest,
    ) -> Option<String> {
        let scope = lock_scope(self.index, owner, manifest);
        if scope.is_empty() {
            return None;
        }
        let lock_file = crate::config::lock::LOCK_FILE;
        let confirm = "run `lunar vendor lock` to confirm";
        let lock = match self.lock() {
            Ok(lock) => lock,
            Err(err) => {
                return Some(format!(
                    "plugin {name} would act on vendor {} of another repository, but {lock_file} cannot be read ({err:#}); {confirm}",
                    scope.join(", ")
                ));
            }
        };
        // Only the row of this very source records anything for it: a row
        // of that name from another entry or URL is another plugin's.
        let from = format!("vendor:{entry}");
        let recorded = lock
            .plugin(name)
            .filter(|row| row.from == from && lock.vendor(entry).is_some_and(|row| row.url == url))
            .map_or(&[][..], |row| row.scope.as_slice());
        let extra: Vec<&str> = scope
            .iter()
            .filter(|id| !recorded.contains(id))
            .map(String::as_str)
            .collect();
        if !extra.is_empty() {
            return Some(format!(
                "plugin {name} would act on vendor {}, which {lock_file} does not record for it; {confirm}",
                extra.join(", ")
            ));
        }
        if !self.other_repositories(lock) {
            // lunar's repository alone has no vendor that could move to
            // another repository: only its URL may have changed since the
            // lock, which its row tells without reading a commit.
            let moved: Vec<&str> = scope
                .iter()
                .filter(|id| {
                    super::vendor::repository_entry(
                        self.project,
                        self.index,
                        self.index.repository_of_vendor(id),
                    )
                    .ok()
                    .is_none_or(|entry| {
                        lock.vendor(&entry.id)
                            .is_none_or(|row| row.url != entry.url)
                    })
                })
                .map(String::as_str)
                .collect();
            if !moved.is_empty() {
                return Some(format!(
                    "plugin {name} would act on vendor {}, whose repository {lock_file} locks at another URL than lunar.toml gives it now; {confirm}",
                    moved.join(", ")
                ));
            }
            return None;
        }
        let owners = match self.owners() {
            Ok(owners) => owners,
            Err(why) => {
                return Some(format!(
                    "plugin {name} would act on vendor {}, but the repositories of the vendors at the commits of {lock_file} cannot be read ({why}); {confirm}",
                    scope.join(", ")
                ));
            }
        };
        let moved: Vec<&str> = scope
            .iter()
            .filter(|id| {
                let now = super::vendor::repository_entry(
                    self.project,
                    self.index,
                    self.index.repository_of_vendor(id),
                )
                .ok()
                .map(|entry| entry.url.as_str());
                now.is_none() || owners.urls.get(id.as_str()).map(String::as_str) != now
            })
            .map(String::as_str)
            .collect();
        if !moved.is_empty() {
            return Some(format!(
                "plugin {name} would act on vendor {}, which {lock_file} records for it in another repository than the one the vendor source has it in now, or whose repository at the locked commits cannot be read; {confirm}",
                moved.join(", ")
            ));
        }
        None
    }
}

/// The vendors of `index` in the scope `scope`, as `(id, repository,
/// directory)`: the lunar.toml entry ID of the vendor's repository, and
/// its directory from that repository's root; for a tree without
/// vendor.toml, the root vendor alone.
fn scope_dirs(index: &VendorIndex, scope: &Scope) -> Vec<(String, String, String)> {
    if index.vendors.is_empty() {
        return if scope.sees(LUNAR_VENDOR) {
            vec![(
                LUNAR_VENDOR.to_string(),
                index.repository_of_vendor(LUNAR_VENDOR).to_string(),
                String::new(),
            )]
        } else {
            Vec::new()
        };
    }
    index
        .vendors
        .iter()
        .filter(|v| scope.sees(v.id()))
        .map(|v| {
            (
                v.id().to_string(),
                index.repository_of_vendor(v.id()).to_string(),
                v.dir.clone(),
            )
        })
        .collect()
}

fn data_error(message: String) -> ConfigError {
    ConfigError::new(message)
        .with_code("config.invalid")
        .with_hint("keep a plugin's data directories to TOML files within lunar's limits, and out of feature directories")
        .with_next("lunar vendor check")
}

/// The data files of `plugin` for a hook: every `*.toml` file directly in
/// each of its data directories at the root of each vendor of its scope
/// (`scope`), read from the indexed source of that vendor's repository
/// (its locked commit, or its `--vendor-dir` tree) and parsed. In vendor order, then by directory
/// and file. A data directory that is or holds a feature is `E-VENDOR`; a
/// file that does not parse is `config.invalid` with its line; more than
/// [`MAX_DATA_FILES`] files, a file over [`MAX_DATA_FILE`] or more than
/// [`MAX_DATA_TOTAL`] in all is an error.
pub fn read_data(index: &VendorIndex, plugin: &Plugin, scope: &Scope) -> Result<Vec<HookData>> {
    let mut out = Vec::new();
    if plugin.manifest.data.is_empty() {
        return Ok(out);
    }
    let mut total = 0u64;
    for (vendor, repo, root) in scope_dirs(index, scope) {
        for name in &plugin.manifest.data {
            let dir = if root.is_empty() {
                name.clone()
            } else {
                format!("{root}/{name}")
            };
            // The directory is the vendor's own, not a directory of
            // another vendor below its root (a member's, say). It is read
            // from the vendor's repository, never by its path: the root
            // vendor of another repository has its root there too.
            let owner = index
                .vendor_in(&repo, &dir)
                .map_or(LUNAR_VENDOR, |v| v.id());
            if owner != vendor {
                return Err(data_error(format!(
                    "{} {dir}/ is a data directory of plugin {} at the root of vendor {vendor}, but it lies in the directory of vendor {owner}; a data directory holds files of the vendor at whose root it is",
                    codes::E_VENDOR,
                    plugin.name
                ))
                .into());
            }
            if let Some(held) = crate::build::vendor_graph::index_files_in(index, &repo, &dir) {
                return Err(data_error(format!(
                    "{} {dir}/ is a data directory of plugin {} and holds {held}; a data directory holds no features",
                    codes::E_VENDOR,
                    plugin.name
                ))
                .into());
            }
            let files: Vec<String> = index
                .list_dir_in(&repo, &dir)?
                .into_iter()
                .filter(|f| f.ends_with(".toml"))
                .collect();
            if out.len() + files.len() > MAX_DATA_FILES {
                return Err(data_error(format!(
                    "plugin {}: its data directories hold more than {MAX_DATA_FILES} files for one hook call",
                    plugin.name
                ))
                .into());
            }
            let bytes = index.read_listed_in(&repo, &files, MAX_DATA_FILE)?;
            for file in files {
                let raw = &bytes[&file];
                let size = raw.len() as u64;
                if size > MAX_DATA_FILE {
                    return Err(data_error(format!(
                        "{file}: a data file of plugin {} is larger than {} KiB",
                        plugin.name,
                        MAX_DATA_FILE >> 10
                    ))
                    .into());
                }
                total += size;
                if total > MAX_DATA_TOTAL {
                    return Err(data_error(format!(
                        "plugin {}: its data files hold more than {} MiB for one hook call",
                        plugin.name,
                        MAX_DATA_TOTAL >> 20
                    ))
                    .into());
                }
                let text = String::from_utf8(raw.clone())
                    .map_err(|_| data_error(format!("{file}: not UTF-8")))?;
                let value: toml::Value = toml::from_str(&text).map_err(|err| {
                    let line = err
                        .span()
                        .map(|span| crate::build::problem::line_of(&text, span.start));
                    data_error(format!(
                        "{}: {}",
                        location(&file, line, None),
                        err.message().trim_end()
                    ))
                    .with_at(location(&file, line, None))
                })?;
                let relative = if root.is_empty() {
                    file.clone()
                } else {
                    file[root.len() + 1..].to_string()
                };
                out.push(HookData {
                    vendor: vendor.clone(),
                    dir: name.clone(),
                    file: relative,
                    value: serde_json::to_value(value)?,
                });
            }
        }
    }
    Ok(out)
}

/// The path of data directory `name` at the root of the vendor `vendor`
/// of `index`; `None` when the index has no such vendor.
pub fn data_dir_of(index: &VendorIndex, vendor: &str, name: &str) -> Option<String> {
    index.vendor_by_id(vendor).map(|v| vendor_path(v, name))
}

/// The longest a hook runs when plugin.toml sets no `timeout`, in seconds.
pub const HOOK_TIMEOUT: u64 = 60;
/// The largest `result.json` a hook may write.
pub const RESULT_LIMIT: u64 = 1 << 20;
/// The largest `record` of a result, serialized.
pub const RECORD_LIMIT: usize = 64 << 10;
/// The longest warning, error or origin of a result.
pub const TEXT_LIMIT: usize = 4 << 10;
/// The longest `not_loaded_log` of a result, in characters.
pub const LOG_LIMIT: usize = 200;
/// Two plugins of one name that vendor working trees declare in
/// different directories (`read`: name, vendor, repository, directory)
/// are `trust.conflict`, as they are at a locked commit: lunar does not
/// pick one of them. One directory of two repositories is two
/// directories.
fn one_dir_per_name(read: &[(String, String, String, String)]) -> Result<(), ConfigError> {
    let mut by_name: BTreeMap<&str, Vec<(&str, &str, &str)>> = BTreeMap::new();
    for (name, vendor, repo, path) in read {
        by_name.entry(name).or_default().push((vendor, repo, path));
    }
    let mut problems = Vec::new();
    let mut first = None;
    for (name, list) in by_name {
        if list
            .iter()
            .all(|(_, repo, path)| (*repo, *path) == (list[0].1, list[0].2))
        {
            continue;
        }
        first.get_or_insert(name);
        let one_repo = list.iter().all(|(_, repo, _)| *repo == list[0].1);
        problems.push(format!(
            "plugin {name} is declared more than once in the vendor working tree{}: {}",
            if one_repo { "" } else { "s" },
            list.iter()
                .map(|(vendor, repo, path)| if one_repo {
                    format!("vendor {vendor} at {path}")
                } else {
                    format!("vendor {vendor} at {path} of {repo}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let Some(name) = first else {
        return Ok(());
    };
    Err(ConfigError::many(problems)
        .with_at(location(
            crate::build::vendor_manifest::VENDOR_FILE,
            None,
            Some(&format!("plugins {name}")),
        ))
        .with_code("trust.conflict")
        .with_why(
            "each plugin name comes from one directory; lunar does not pick one of two declarations",
        )
        .with_hint("rename one of the plugins, or have one vendor stop declaring it")
        .with_next("lunar vendor show"))
}

/// A plugin with hooks, as the build found it.
#[derive(Debug, Clone)]
pub struct HookPlugin {
    pub plugin: Plugin,
    /// Why it may not run: lunar.lock does not lock it as vendor.toml
    /// declares it, its working-tree permission exceeds the vendor's level
    /// in trust.toml, or, for a locked plugin of another repository than
    /// lunar's, its permission is above the `plugins` level that trust.toml
    /// gives that repository's URL; or it acts on a vendor of another
    /// repository that its lock row does not approve
    /// ([`Approvals::problem`]). `None` when it may.
    pub problem: Option<String>,
}

/// The plugins with hooks of one build: the project's, those that the
/// vendors of the indexed source declare and the locked ones of the
/// vendors without features, sorted by name.
#[derive(Debug, Default)]
pub struct HookPlugins {
    pub plugins: Vec<HookPlugin>,
    /// Declared plugins with hooks that cannot be extracted from the
    /// locked commit: every hook stage fails on them.
    pub broken: Vec<super::vendor::Broken>,
    /// Declared vendor plugins that a project plugin of the same name
    /// shadows (project override), hooks or not.
    pub shadowed: Vec<super::vendor::Shadowed>,
    working_tree_problems: Vec<ConfigError>,
    /// The entries of `requires` of each plugin with hooks that has some,
    /// judged without a build, by name.
    requires: BTreeMap<String, Vec<lunar_plugin_api::Requirement>>,
    /// Why plugins that manage the build cannot run for what they require
    /// ([`super::requires::Graph::closure_problems`]): every build fails.
    closure: Vec<String>,
    /// The plugins `requires` was judged against, when one has it.
    graph: Option<super::requires::Graph>,
    /// Where vendor plugins were extracted; removed with this value.
    _scratch: Option<super::vendor::Scratch>,
}

/// Why a plugin with `manifest` from the repository `url` may not run:
/// its permission is above the `plugins` level that trust.toml gives
/// `url`. A plugin that only registers keys runs nothing.
fn above_cap(
    trust: &crate::config::trust::Trust,
    url: &str,
    manifest: &Manifest,
) -> Option<String> {
    let cap = crate::config::trust::plugin_cap(trust, url);
    let permission = manifest.effective_permission();
    (permission.level() > cap).then(|| {
        format!(
            "its permission {} is above the plugins level {cap} that {} gives the vendor's repository {}",
            permission.as_str(),
            crate::config::trust::TRUST_FILE,
            crate::config::trust::display_url(
                &crate::config::trust::normalize(url).unwrap_or_else(|_| url.to_string())
            )
        )
    })
}

impl HookPlugins {
    /// `plugins` sorted by name, for a caller that found them itself.
    pub fn of(mut plugins: Vec<HookPlugin>) -> HookPlugins {
        plugins.sort_by(|a, b| a.plugin.name.cmp(&b.plugin.name));
        HookPlugins {
            plugins,
            ..HookPlugins::default()
        }
    }

    /// The plugins with hooks of a build of `project` from the vendor
    /// source `index`: the project's own, and the plugins that the
    /// vendors of `index` declare and the project's do not override, each
    /// read from the repository of the vendor that declares it. From a
    /// repository given as a working tree (`--vendor-dir`) declared
    /// plugins are read in place; links and special files on the manifest
    /// path fail every hook stage. A plugin read in place, or locked in a
    /// repository other than lunar's, whose permission is above the
    /// `plugins` level that trust.toml gives the URL of its repository
    /// keeps that as its [`HookPlugin::problem`], and so does every vendor
    /// plugin that would act on another repository than its row of the
    /// lock the index is bound to approves ([`Approvals`]). From a locked
    /// commit, lunar extracts the plugins from the commit, runs the text
    /// the index read and records a problem for a lock entry that differs
    /// from the declaration. Plugins without hooks are left out.
    pub fn load(project: &Project, home: &Home, index: &VendorIndex) -> Result<HookPlugins> {
        let own = super::own_plugins(project)?;
        // A project plugin that overrides the plugin a feature names drives
        // that feature, so it must be able to.
        let overriding = crate::build::binding::override_problems(index, &own);
        if !overriding.is_empty() {
            return Err(ConfigError::many(overriding)
                .with_code("config.invalid")
                .with_why("a feature names the plugin whose hooks drive it, and a project plugin of the same name runs instead of the vendor's")
                .with_hint("give the project's plugin a plan hook or a key whose selects lists the feature, or rename it so that it does not override the vendor's plugin")
                .with_next("lunar plugin list")
                .into());
        }
        let mut plugins: Vec<HookPlugin> = own
            .iter()
            .filter(|p| !p.manifest.hooks.is_empty())
            .map(|p| HookPlugin {
                plugin: p.clone(),
                problem: None,
            })
            .collect();
        // Each declared plugin is read from the repository of the vendor
        // that declares it: in place from a working tree (`--vendor-dir`),
        // otherwise as the index read it at the locked commit.
        let dirs = super::vendor::declared_dirs(project, index)?;
        let texts = super::vendor::indexed_texts(index, &dirs)?;
        let mut found = HookPlugins::default();
        // What a plugin that acts on another repository is checked
        // against: read only for such a plugin.
        let approvals = Approvals::new(project, index, Some(home));
        // The declared plugins with hooks read in place, with the entry of
        // their repository and its working tree.
        let mut in_place = Vec::new();
        // The names of the declared plugins with hooks read at a locked
        // commit, which run as the lock has them.
        let mut locked_names: Vec<String> = Vec::new();
        // Every declaration read in place, as (name, vendor, repository,
        // directory).
        let mut read = Vec::new();
        // Every declared plugin.toml read, with its vendor, its file and,
        // for one read in place, the entry of its repository.
        let mut declared: Vec<(
            String,
            String,
            Manifest,
            Option<&crate::config::VendorEntry>,
        )> = Vec::new();
        // Declared plugins of a working tree that cannot be read, with why.
        let mut unreadable: Vec<(String, String)> = Vec::new();
        for d in &dirs {
            let dir_name = d.dir_name();
            if let Some(winner) = own.iter().find(|p| p.name == dir_name) {
                found.shadowed.push(super::vendor::Shadowed {
                    name: dir_name.to_string(),
                    from: format!("vendor:{}", d.entry.id),
                    path: d.path.to_string(),
                    by: winner.dir.clone(),
                });
                continue;
            }
            let working_bytes;
            let bytes = if let Some(root) = d.root {
                working_bytes =
                    match super::vendor::read_working_manifest(root, &d.file, d.entry, dir_name) {
                        Ok(bytes) => bytes,
                        Err(problem) => {
                            unreadable.push((dir_name.to_string(), problem.problems.join("; ")));
                            found.working_tree_problems.push(problem);
                            continue;
                        }
                    };
                working_bytes.as_deref()
            } else {
                texts
                    .get(&(d.repo.to_string(), d.file.clone()))
                    .map(Vec::as_slice)
            };
            // The bindings, hooks and keys were checked on the indexed text.
            if let Some(err) =
                crate::build::binding::snapshot_error(index, d.owner.id(), d.path, bytes)
            {
                return Err(err.into());
            }
            let Some(bytes) = bytes else {
                continue;
            };
            let text = String::from_utf8_lossy(bytes).into_owned();
            let label = std::path::PathBuf::from(format!("vendor {}: {}", d.owner.id(), d.path));
            let manifest = super::discover::check_named(&label, dir_name, &text)?;
            if d.root.is_some() {
                read.push((
                    manifest.name.clone(),
                    d.owner.id().to_string(),
                    d.repo.to_string(),
                    d.path.to_string(),
                ));
            }
            declared.push((
                d.owner.id().to_string(),
                d.file.clone(),
                manifest.clone(),
                d.root.map(|_| d.entry),
            ));
            if !manifest.hooks.is_empty() {
                match d.root {
                    Some(root) => in_place.push((d, manifest, text, root)),
                    None => locked_names.push(manifest.name.clone()),
                }
            }
        }
        // The plugins that manage the build need what their hard entries
        // name at every build, so the build judges `requires` against
        // every plugin it can see, even when none has hooks; the plan
        // reports what the others' turn off.
        // The plugins with hooks of the vendors without features run only
        // when a loaded vendor requires their vendor: their hooks act on
        // the vendors that do and on nothing else.
        let featureless_hooked: Vec<String> = index
            .featureless
            .iter()
            .filter(|v| !Scope::of_vendor(index, &v.id).acts_on_no_vendor())
            .flat_map(|v| &v.plugins)
            .filter(|d| !d.manifest.hooks.is_empty())
            .map(|d| d.manifest.name.clone())
            .collect();
        let judged = own
            .iter()
            .map(|p| &p.manifest)
            .chain(declared.iter().map(|(_, _, manifest, _)| manifest))
            .chain(
                index
                    .featureless
                    .iter()
                    .flat_map(|v| &v.plugins)
                    .map(|d| &d.manifest),
            )
            .any(|manifest| !manifest.requires.is_empty());
        // The declared plugins as nodes of that judgement, and those that
        // cannot be used.
        let mut nodes = Vec::new();
        let mut broken = Vec::new();
        if !in_place.is_empty()
            || !locked_names.is_empty()
            || !featureless_hooked.is_empty()
            || judged
        {
            let trust = crate::config::trust::Trust::load(&project.root)?;
            // One directory per name, as for a locked commit
            // (vendor::lock_entries): the build keys a plugin's log and
            // record by its name.
            one_dir_per_name(&read)?;
            // A working tree is not locked: its plugins run only up to the
            // level that trust.toml gives the URL of its repository, as a
            // locked plugin of another repository does.
            if judged {
                for (owner, file, manifest, entry) in &declared {
                    let Some(entry) = entry else {
                        continue;
                    };
                    let problem = above_cap(&trust, &entry.url, manifest).or_else(|| {
                        approvals.problem(&manifest.name, &entry.id, &entry.url, owner, manifest)
                    });
                    nodes.push(
                        super::requires::Node::of_manifest(
                            manifest,
                            format!("vendor:{}", entry.id),
                            Some(owner.clone()),
                            problem,
                        )
                        .at(file.clone()),
                    );
                }
                broken.append(&mut unreadable);
            }
            for (d, manifest, text, root) in in_place {
                // A plugin read in place that acts on another repository
                // does so only as the lock records it for its own entry.
                let problem = above_cap(&trust, &d.entry.url, &manifest).or_else(|| {
                    approvals.problem(
                        &manifest.name,
                        &d.entry.id,
                        &d.entry.url,
                        d.owner.id(),
                        &manifest,
                    )
                });
                plugins.push(HookPlugin {
                    plugin: Plugin {
                        name: manifest.name.clone(),
                        dir: std::path::absolute(root.join(d.path))
                            .unwrap_or_else(|_| root.join(d.path)),
                        manifest,
                        manifest_text: text,
                        origin: Origin::Vendor {
                            id: d.entry.id.clone(),
                            owner: d.owner.id().to_string(),
                            url: d.entry.url.clone(),
                            path: d.path.to_string(),
                            commit: String::new(),
                        },
                        // Read in place: lunar made no directory for it,
                        // wherever the working tree lies.
                        extracted: None,
                    },
                    problem,
                });
            }
            // The repositories read in place, by lunar.toml entry ID: their
            // plugins are not taken from the lock.
            let mut trees: Vec<&str> = Vec::new();
            let mut locked_part = index.parts().is_empty();
            for part in index.parts() {
                if index.dir_of(&part.repo).is_some() {
                    trees.push(&super::vendor::repository_entry(project, index, &part.repo)?.id);
                } else {
                    locked_part = true;
                }
            }
            // The plugins of the other repositories with features and of
            // the vendors without features come from the lock.
            let used = !featureless_hooked.is_empty()
                || (judged && index.featureless.iter().any(|v| !v.plugins.is_empty()));
            if locked_part || used {
                if used
                    && let Some((name, theirs)) = read.iter().find_map(|(name, ..)| {
                        index
                            .featureless
                            .iter()
                            .find(|v| v.plugins.iter().any(|d| d.manifest.name == *name))
                            .map(|v| (name, v.id.as_str()))
                    })
                {
                    return Err(ConfigError::new(format!(
                        "plugin {name} is declared by the vendor working tree and by the vendor without features {theirs}"
                    ))
                    .with_code("trust.conflict")
                    .with_why("each plugin name comes from one directory; lunar does not pick one of two declarations")
                    .with_hint("rename one of the plugins, or have one vendor stop declaring it")
                    .with_next("lunar vendor show")
                    .into());
                }
                let lock = approvals.lock()?;
                // The plugins run from the commits that were indexed (and
                // judged), not from a lock written since.
                for part in index.parts() {
                    let Some(indexed) = index.commit_of(&part.repo) else {
                        continue;
                    };
                    let entry = super::vendor::repository_entry(project, index, &part.repo)?;
                    let locked = lock.vendor(&entry.id).map(|row| row.commit.as_str());
                    if locked != Some(indexed) {
                        let of = if entry.id == LUNAR_VENDOR {
                            String::new()
                        } else {
                            format!(" of {}", entry.id)
                        };
                        return Err(ConfigError::new(format!(
                            "{} now locks vendor commit {}{of}, but this command read the vendor source at {indexed}: the lock changed while it ran",
                            crate::config::lock::LOCK_FILE,
                            locked.unwrap_or("none")
                        ))
                        .with_code("vendor.lock_mismatch")
                        .with_hint("run the command again once `lunar vendor lock` has finished")
                        .into());
                    }
                }
                let mut vendor =
                    super::vendor::discover_without(project, home, lock, &own, &trees)?;
                // The plugins of the indexed vendors run from the text the
                // index read at the same commit.
                for (plugin, _) in &vendor.plugins {
                    if let Origin::Vendor { owner, path, .. } = &plugin.origin
                        && index.vendor_by_id(owner).is_some()
                        && let Some(err) = crate::build::binding::snapshot_error(
                            index,
                            owner,
                            path,
                            Some(plugin.manifest_text.as_bytes()),
                        )
                    {
                        return Err(err.into());
                    }
                }
                // A name read in place comes from no other declaration.
                let taken = vendor
                    .plugins
                    .iter()
                    .map(|(plugin, _)| (&plugin.name, &plugin.origin))
                    .filter_map(|(name, origin)| match origin {
                        Origin::Vendor { id, .. } => Some((name.as_str(), id.as_str())),
                        Origin::Project | Origin::Global { .. } => None,
                    })
                    .chain(
                        vendor
                            .broken
                            .iter()
                            .map(|b| (b.name.as_str(), b.from.trim_start_matches("vendor:"))),
                    );
                for (name, theirs) in taken {
                    if let Some((_, _, repo, _)) = read.iter().find(|(n, ..)| n == name) {
                        return Err(ConfigError::new(format!(
                            "plugin {name} is declared by the working tree of {repo} and by {theirs} at its locked commit"
                        ))
                        .with_code("trust.conflict")
                        .with_why("each plugin name comes from one directory; lunar does not pick one of two declarations")
                        .with_hint("rename one of the plugins, or have one vendor stop declaring it")
                        .with_next("lunar vendor show")
                        .into());
                    }
                }
                // Another repository runs its plugins only up to the level
                // that trust.toml gives its URL; lunar's locked plugins have
                // the trust of its lock. Every vendor plugin acts on
                // another repository only as its row of the lock records.
                let lunar = &project.config.lunar_vendor().id;
                for (plugin, problem) in &mut vendor.plugins {
                    if let Origin::Vendor { id, url, .. } = &plugin.origin
                        && problem.is_none()
                    {
                        if id != lunar {
                            *problem = above_cap(&trust, url, &plugin.manifest);
                        }
                        *problem = problem.take().or_else(|| approvals.of_plugin(plugin));
                    }
                }
                if judged {
                    nodes.extend(vendor.plugins.iter().map(|(plugin, problem)| {
                        super::requires::Node::of(plugin, problem.clone())
                    }));
                    broken.extend(
                        vendor
                            .broken
                            .iter()
                            .map(|b| (b.name.clone(), b.reason.clone())),
                    );
                }
                let names: Vec<&str> = locked_names
                    .iter()
                    .chain(&featureless_hooked)
                    .map(String::as_str)
                    .collect();
                plugins.extend(
                    vendor
                        .plugins
                        .into_iter()
                        .filter(|(p, _)| names.contains(&p.name.as_str()))
                        .map(|(plugin, problem)| HookPlugin { plugin, problem }),
                );
                found.broken.extend(
                    vendor
                        .broken
                        .into_iter()
                        .filter(|b| names.contains(&b.name.as_str())),
                );
                found._scratch = vendor.scratch;
            }
        }
        plugins.sort_by(|a, b| a.plugin.name.cmp(&b.plugin.name));
        if judged {
            let mut graph = super::requires::Graph::new("the project's and the vendors' plugins");
            for plugin in &own {
                graph.add(super::requires::Node::of(plugin, None));
            }
            for node in nodes {
                graph.add(node);
            }
            for (name, why) in broken {
                graph.add_broken(&name, why);
            }
            let view = super::requires::View::of(index);
            found.closure = graph.closure_problems(view);
            for hooked in &plugins {
                if !hooked.plugin.manifest.requires.is_empty() {
                    found.requires.insert(
                        hooked.plugin.name.clone(),
                        graph.judge(&hooked.plugin.name, view),
                    );
                }
            }
            found.graph = Some(graph);
        }
        found.plugins = plugins;
        Ok(found)
    }

    /// The entries of `requires` of the plugin with hooks `name`, judged;
    /// empty when it has none.
    pub fn requires_of(&self, name: &str) -> Vec<lunar_plugin_api::Requirement> {
        self.requires.get(name).cloned().unwrap_or_default()
    }

    /// N-OFF lines (formatted problems) for what `requires` of the build's
    /// plugins turns off, with the features `active` of the build `name`
    /// deciding feature entries.
    pub fn off_lines(
        &self,
        index: &VendorIndex,
        name: &str,
        active: &std::collections::BTreeSet<String>,
    ) -> Vec<String> {
        let Some(graph) = &self.graph else {
            return Vec::new();
        };
        let view = super::requires::View {
            index: Ok(index),
            build: Some(super::requires::Built {
                name,
                active: Some(active),
            }),
        };
        graph
            .off_lines(view, false, |_| true)
            .into_iter()
            .map(|(file, line)| {
                crate::build::problem::Problem::new(codes::N_OFF, None, file, line).to_string()
            })
            .collect()
    }

    /// The error that stops every build: a plugin that manages the build
    /// cannot run for what it requires (`plugin.dependency_unmet`).
    pub fn requires_error(&self) -> Option<ConfigError> {
        (!self.closure.is_empty())
            .then(|| super::requires::unmet_error(self.closure.clone(), "lunar plugin list"))
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty() && self.broken.is_empty() && self.working_tree_problems.is_empty()
    }

    /// The error that stops every hook stage: a declared plugin of a
    /// working tree that cannot be read, or one that cannot be extracted
    /// from the locked commit.
    pub fn unusable(&self) -> Option<anyhow::Error> {
        if let Some(problem) = self.working_tree_problems.first() {
            return Some(problem.clone().into());
        }
        self.broken
            .first()
            .map(|broken| super::vendor::not_extracted(broken).into())
    }

    /// The embed plugin that feature `id` of `index` names, as this build
    /// finds it: absent (the feature names none, or its vendor does not
    /// declare it with an embed hook in the indexed plugin.toml), shadowed
    /// by a project plugin of the same name, or found.
    pub fn embed_plugin(&self, index: &VendorIndex, id: &str) -> EmbedPluginOf<'_> {
        let Some(declared) = index.bound_plugin(id).filter(|p| p.hooks("embed")) else {
            return EmbedPluginOf::None;
        };
        // The same directory of the same repository: another repository
        // may have a plugin at that path too.
        let from = format!("vendor:{}", index.repository_of_vendor(&declared.vendor));
        if let Some(shadowed) = self.shadowed.iter().find(|s| {
            s.name == declared.name
                && s.path == declared.path
                && (index.parts().len() <= 1 || s.from == from)
        }) {
            return EmbedPluginOf::Shadowed(shadowed);
        }
        self.plugins
            .iter()
            .find(|p| {
                p.plugin.name == declared.name
                    && p.plugin.manifest.hooks.contains(&Stage::Embed)
                    && matches!(
                        &p.plugin.origin,
                        Origin::Vendor { owner, path, .. }
                            if *owner == declared.vendor && *path == declared.path
                    )
            })
            .map_or(EmbedPluginOf::None, EmbedPluginOf::Found)
    }

    /// The embed plugin of each feature of `targets` (the selected builtin
    /// features with `generated` entries) as this build finds it, with the
    /// targets that name it, by plugin name: the one assignment that both
    /// `lunar build --plan` and the embed stage go by. The lines of
    /// `build.embed_incomplete` when a target names no plugin, or names one
    /// that is absent or that a project plugin shadows.
    pub fn embed_assignment<'a>(
        &'a self,
        index: &VendorIndex,
        targets: &[&str],
    ) -> std::result::Result<Vec<(&'a HookPlugin, Vec<String>)>, Vec<String>> {
        let mut runs: Vec<(&HookPlugin, Vec<String>)> = Vec::new();
        let mut missing: BTreeMap<String, (Vec<&str>, String)> = BTreeMap::new();
        for id in targets {
            let Some(name) = index.plugin_of(id) else {
                missing
                    .entry(String::new())
                    .or_insert_with(|| (Vec::new(), String::new()))
                    .0
                    .push(id);
                continue;
            };
            match self.embed_plugin(index, id) {
                EmbedPluginOf::Found(hooked) => {
                    match runs
                        .iter_mut()
                        .find(|(h, _)| h.plugin.name == hooked.plugin.name)
                    {
                        Some((_, ids)) => ids.push(id.to_string()),
                        None => runs.push((hooked, vec![id.to_string()])),
                    }
                }
                EmbedPluginOf::None => {
                    let declared = index
                        .bound_plugin(id)
                        .map(|p| format!("vendor {}: {}", p.vendor, p.path))
                        .unwrap_or_else(|| format!("vendor {}", index.vendor_of(id)));
                    missing
                        .entry(name.to_string())
                        .or_insert_with(|| {
                            (
                                Vec::new(),
                                format!("and this build has no embed plugin {name} ({declared}) to write them"),
                            )
                        })
                        .0
                        .push(id);
                }
                EmbedPluginOf::Shadowed(shadowed) => {
                    missing
                        .entry(name.to_string())
                        .or_insert_with(|| {
                            (
                                Vec::new(),
                                format!(
                                    "and its embed plugin {} ({}) is shadowed by the project's plugin at {}",
                                    shadowed.name,
                                    shadowed.path,
                                    shadowed.by.display()
                                ),
                            )
                        })
                        .0
                        .push(id);
                }
            }
        }
        if missing.is_empty() {
            runs.sort_by(|a, b| a.0.plugin.name.cmp(&b.0.plugin.name));
            return Ok(runs);
        }
        Err(missing
            .into_iter()
            .map(|(name, (ids, why))| {
                if name.is_empty() {
                    format!(
                        "{} {} generated entries and name{} no embed plugin to write them",
                        ids.join(", "),
                        if ids.len() == 1 { "has" } else { "have" },
                        if ids.len() == 1 { "s" } else { "" }
                    )
                } else {
                    format!(
                        "{} name{} the embed plugin {name} for {} generated entries, {why}",
                        ids.join(", "),
                        if ids.len() == 1 { "s" } else { "" },
                        if ids.len() == 1 { "its" } else { "their" },
                    )
                }
            })
            .collect())
    }

    /// The plugins whose `hooks` list `stage`, by name.
    pub fn of_stage(&self, stage: Stage) -> impl Iterator<Item = &HookPlugin> {
        self.plugins
            .iter()
            .filter(move |p| p.plugin.manifest.hooks.contains(&stage))
    }
}

/// The embed plugin of one vendor in a build ([`HookPlugins::embed_plugin`]).
#[derive(Debug, Clone, Copy)]
pub enum EmbedPluginOf<'a> {
    /// The vendor declares none, or this build does not have it.
    None,
    /// A project plugin of the same name shadows it; its embed hook never
    /// runs.
    Shadowed(&'a super::vendor::Shadowed),
    Found(&'a HookPlugin),
}

/// What the hooks of a build read besides their input.
pub struct HookEnv<'a> {
    pub home: &'a Home,
    /// The vendor source of the build.
    pub index: &'a VendorIndex,
    /// The keys of the build ([`crate::plugin::keys::Registry::for_build`]).
    pub registry: &'a Registry,
    /// lunar's executable: the sandbox probe runs it.
    pub lunar_exe: &'a Path,
    /// The bubblewrap to use instead of probing for one (tests).
    pub bwrap: Option<Bwrap>,
}

/// What the build gives the hooks of one stage.
#[derive(Clone, Copy)]
pub struct HookInput<'a> {
    pub stage: Stage,
    pub profile: Option<&'a str>,
    /// The kernel branch of the build.
    pub branch: &'a str,
    pub device: Option<&'a str>,
    /// The checked keys of the profile ([`crate::config::Profile::checked_keys`]).
    pub keys: &'a CheckedKeys,
    /// The features of the stage, of every vendor: at `plan` those the
    /// profile, the board layers and the keys name; at `configure` the
    /// planned ones, each with its declared options. Each plugin sees
    /// those of its scope.
    pub features: &'a [HookFeature],
    /// The device's stock module sets in order (`build.sets`).
    pub sets: &'a [String],
    /// At `plan`: the selected module groups that lunar builds, as
    /// `{id, vendor}` (`groups` of the context).
    pub groups: &'a [HookGroup],
}

/// What one plugin's hook answered, checked against its scope and
/// lunar's limits.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookOutput {
    pub plugin: String,
    /// `project` or `vendor:<id>`.
    pub from: String,
    /// The vendor that brings the plugin; `None` for the project's own.
    pub vendor: Option<String>,
    /// The plugin's plugin.toml ([`manifest_file`]).
    pub file: String,
    pub stage: Stage,
    /// At `plan`: feature IDs to select, each once, in the plugin's order.
    pub select: Vec<String>,
    /// At `configure`: feature ID to option name to value.
    pub options: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    pub expect: Option<HookExpect>,
    pub record: Option<serde_json::Value>,
    pub warnings: Vec<String>,
}

/// The plugin.toml of `plugin`: in its vendor repository for a vendor's
/// plugin, the path on disk for the project's own (the output relates it
/// to the project).
pub fn manifest_file(plugin: &Plugin) -> String {
    match &plugin.origin {
        Origin::Vendor { path, .. } | Origin::Global { path, .. } => {
            format!("{path}/{}", super::MANIFEST_FILE)
        }
        Origin::Project => plugin.dir.join(super::MANIFEST_FILE).display().to_string(),
    }
}

/// The embed plugins of a round, by name, each with the targets assigned
/// to it.
pub type EmbedRuns = Vec<(String, Vec<String>)>;

/// `plugin <name> (<from>)`, the subject of a hook's messages.
pub(crate) fn subject(plugin: &Plugin) -> String {
    format!("plugin {} ({})", plugin.name, plugin.origin.label())
}

/// The `plugin.hook_failed` error: the hook crashed, timed out or
/// answered what lunar cannot take.
pub(crate) fn hook_failed(plugin: &Plugin, stage: Stage, why: impl fmt::Display) -> anyhow::Error {
    ConfigError::new(format!("{}: the {stage} hook failed: {why}", subject(plugin)))
        .with_code("plugin.hook_failed")
        .with_why("a hook runs in the sandbox and answers in result.json within the limits and the scope of protocol v2; lunar does not build on an answer it cannot check")
        .with_hint("fix the plugin, or ask its vendor to; `lunar plugin show <name>` shows where it comes from")
        .with_next(format!("lunar plugin show {}", plugin.name))
        .with_exit_code(crate::infra::report::EXIT_FAILURE)
        .into()
}

/// The `plugin.hook_rejected` error: the hook answered `errors`.
pub(crate) fn hook_rejected(plugin: &Plugin, errors: &[String]) -> anyhow::Error {
    let subject = subject(plugin);
    ConfigError::many(
        errors
            .iter()
            .map(|e| format!("{subject}: {}", display_text(e)))
            .collect(),
    )
    .with_code("plugin.hook_rejected")
    .with_why("a plugin's hook found a problem in the build's configuration")
    .with_hint("fix what the plugin names, in the profile, the board files or the vendor's data")
    .with_next(format!("lunar plugin show {}", plugin.name))
    .with_exit_code(crate::infra::report::EXIT_CONFIG)
    .into()
}

/// The keys `plugin` registers, as its hook reads them: the checked value
/// when a file writes the key, else its default.
fn hook_keys(
    registry: &Registry,
    plugin: &Plugin,
    keys: &CheckedKeys,
) -> Result<BTreeMap<String, HookKey>> {
    let from = plugin.origin.label();
    let mut out = BTreeMap::new();
    for registered in registry
        .keys()
        .filter(|r| r.source.plugin == plugin.name && r.source.from == from)
    {
        let written = keys.values.iter().find(|v| v.key == registered.key);
        let (value, origins) = match written {
            Some(v) => (serde_json::to_value(&v.value)?, v.origins.clone()),
            None => (
                serde_json::to_value(registered.spec.default_value())?,
                Vec::new(),
            ),
        };
        out.insert(registered.key.clone(), HookKey { value, origins });
    }
    Ok(out)
}

/// The context of `plugin`'s hook for `input`: its keys, the features and
/// data of its scope, with the sandbox's paths.
pub fn context_for(env: &HookEnv, plugin: &Plugin, input: &HookInput) -> Result<HookContext> {
    let scope = Scope::of(env.index, plugin);
    let mut context = base_context(env, plugin, input.stage, &scope, input.keys)?;
    context.targets = targets_of(env.index, plugin, &scope);
    context.build = lunar_plugin_api::HookBuild {
        profile: input.profile.map(str::to_string),
        branch: input.branch.to_string(),
        device: input.device.map(str::to_string),
        sets: input.sets.to_vec(),
    };
    context.features = input
        .features
        .iter()
        .filter(|f| scope.sees(&f.vendor))
        .map(|f| HookFeature {
            options: match input.stage {
                Stage::Plan | Stage::Embed | Stage::Scan | Stage::Generate | Stage::Inspect => None,
                Stage::Configure => Some(f.options.clone().unwrap_or_default()),
            },
            generated: None,
            blobs: None,
            ..f.clone()
        })
        .collect();
    if input.stage == Stage::Plan {
        // The module groups of its scope ([`Scope::sees_group`]): a vendor
        // without features never gets those of another vendor or of a
        // source repository vendor, and no plugin those of another
        // repository with features whose vendor it does not see.
        context.groups = Some(
            input
                .groups
                .iter()
                .filter(|group| scope.sees_group(env.index, &group.vendor))
                .cloned()
                .collect(),
        );
    }
    Ok(context)
}

/// What the context of every hook of `plugin` (scope `scope`) holds at
/// `stage`: the plugin, the sandbox's paths, its keys (from the checked
/// keys `keys`) and its data. The caller adds the build, the features and
/// what its stage gives.
pub(crate) fn base_context(
    env: &HookEnv,
    plugin: &Plugin,
    stage: Stage,
    scope: &Scope,
    keys: &CheckedKeys,
) -> Result<HookContext> {
    Ok(HookContext {
        schema_version: HOOK_SCHEMA_VERSION,
        stage,
        plugin: lunar_plugin_api::HookPlugin {
            name: plugin.name.clone(),
            version: plugin.manifest.version.clone(),
            dir: SANDBOX_PLUGIN_DIR.into(),
            vendor: scope.owner.clone(),
        },
        run: lunar_plugin_api::HookRun {
            dir: SANDBOX_RUN_DIR.into(),
        },
        keys: hook_keys(env.registry, plugin, keys)?,
        data: read_data(env.index, plugin, scope)?,
        ..HookContext::default()
    })
}

/// The results of hooks run in this process, by plugin identity and
/// context: the same hook with the same context answers the same, and a
/// build asks for a profile more than once (`check --all`, `--plan`).
fn memo() -> &'static Mutex<BTreeMap<String, HookResult>> {
    static MEMO: OnceLock<Mutex<BTreeMap<String, HookResult>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn memo_key(plugin: &Plugin, program: &Path, context: &[u8]) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in [
        plugin.name.as_bytes(),
        plugin.origin.label().as_bytes(),
        super::cargo::content_key(&plugin.dir)?.as_bytes(),
        program.as_os_str().as_encoded_bytes(),
        context,
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    Ok(crate::source::content::hex(&hash.finalize()))
}

/// Runs the hooks of `input.stage` of `plugins` in name order, each in the
/// sandbox, and checks each answer. A plugin that cannot run (no working
/// bubblewrap, a Rust plugin not fetched, a vendor plugin not locked or
/// not extracted) is an error, as is any answer outside the plugin's
/// scope or lunar's limits (`plugin.hook_failed`) and any answer with
/// `errors` (`plugin.hook_rejected`).
pub fn run_stage(
    env: &HookEnv,
    plugins: &HookPlugins,
    input: &HookInput,
) -> Result<Vec<HookOutput>> {
    // The build runs embed hooks one vendor at a time, with files to
    // check and write (super::embed); feature resolution never does.
    anyhow::ensure!(
        input.stage != Stage::Embed,
        "the embed stage runs through the embed engine, not with feature resolution"
    );
    if let Some(err) = plugins.unusable() {
        return Err(err);
    }
    let mut outputs = Vec::new();
    for hooked in plugins.of_stage(input.stage) {
        let plugin = &hooked.plugin;
        let mut context = context_for(env, plugin, input)?;
        context.requires = plugins.requires_of(&plugin.name);
        let bytes = serde_json::to_vec(&context)?;
        let (bwrap, entry) = prepare(env, hooked)?;
        let key = memo_key(plugin, &entry.program, &bytes)?;
        let known = memo().lock().ok().and_then(|m| m.get(&key).cloned());
        let result = match known {
            Some(result) => result,
            None => {
                let result = execute(env.home, plugin, input.stage, &bwrap, &entry, &bytes)?;
                if let Ok(mut memo) = memo().lock() {
                    memo.insert(key, result.clone());
                }
                result
            }
        };
        outputs.push(check_result(env, plugin, &context, input, result)?);
    }
    Ok(outputs)
}

/// The bubblewrap and the entry program that run `hooked`'s hooks: a
/// plugin that lunar.lock does not lock as declared does not run, and a
/// Rust plugin is built (offline, in the sandbox) first.
pub(crate) fn prepare(env: &HookEnv, hooked: &HookPlugin) -> Result<(Bwrap, super::ResolvedEntry)> {
    let plugin = &hooked.plugin;
    if let Some(problem) = &hooked.problem {
        return Err(super::vendor::not_locked(plugin, problem).into());
    }
    let bwrap = match &env.bwrap {
        Some(bwrap) => bwrap.clone(),
        None => sandbox::available(env.lunar_exe, false).map_err(|found| {
            sandbox::unavailable(&plugin.name, Permission::Sandbox.as_str(), &found, false)
        })?,
    };
    let entry = v2::entry(env.home, plugin, &bwrap, env.lunar_exe)?;
    Ok((bwrap, entry))
}

/// Runs `entry` of `plugin` once in bubblewrap without network, with
/// `context` on stdin and in `context.json`, and reads its `result.json`.
fn execute(
    home: &Home,
    plugin: &Plugin,
    stage: Stage,
    bwrap: &Bwrap,
    entry: &super::ResolvedEntry,
    context: &[u8],
) -> Result<HookResult> {
    let run = v2::RunDir::new(home, "hook", &plugin.name)?;
    execute_in(home, &run, plugin, stage, (bwrap, entry), context, &[])
}

/// [`execute`] in the run directory `run`, which the caller keeps (and
/// drops) to read more of what the hook wrote: lunar writes
/// `context.json` and each file of `inputs` (name and bytes) into it
/// first. The sandbox binds `run` writable and, in the scratch
/// directory, nothing else but the plugin's own extraction.
pub(super) fn execute_in(
    home: &Home,
    run: &v2::RunDir,
    plugin: &Plugin,
    stage: Stage,
    (bwrap, entry): (&Bwrap, &super::ResolvedEntry),
    context: &[u8],
    inputs: &[(&str, &[u8])],
) -> Result<HookResult> {
    v2::Execution {
        home,
        plugin,
        bwrap,
        entry,
        run,
        context,
        inputs,
        sources: &[],
        timeout: plugin.manifest.timeout.unwrap_or(HOOK_TIMEOUT),
        result_limit: RESULT_LIMIT,
    }
    .execute(
        |bytes| {
            serde_json::from_slice(bytes).map_err(|error| {
                format!(
                    "result.json is not a protocol v2 result: {}",
                    display_text(&error.to_string())
                )
            })
        },
        |why| hook_failed(plugin, stage, why),
    )
}

/// The problem of a warning, error or origin text of a result.
fn text_problem(what: &str, text: &str) -> Option<String> {
    if text.len() > TEXT_LIMIT {
        Some(format!(
            "{what} is longer than {TEXT_LIMIT} bytes: {}…",
            display_text(&text.chars().take(80).collect::<String>())
        ))
    } else if text.chars().any(char::is_control) {
        Some(format!(
            "{what} {} has control characters",
            display_text(text)
        ))
    } else {
        None
    }
}

/// Whether `text`, a string or enum option value that a hook sets, has a
/// character that make or the config fragment would read as more than
/// text: a control character, `$`, `#`, `"` or `\`. Module form pastes
/// the value into make arguments.
fn unsafe_option_text(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() || matches!(c, '$' | '#' | '"' | '\\'))
}

/// Whether `value` fits a feature option of `kind`.
fn option_fits(kind: &str, value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (kind, value) {
        ("bool", Value::Bool(_)) => true,
        ("tristate", Value::String(s)) => matches!(s.as_str(), "y" | "m" | "n"),
        ("string" | "enum", Value::String(_)) => true,
        ("int", Value::Number(n)) => n.is_i64(),
        ("hex", Value::String(s)) => s
            .strip_prefix("0x")
            .or_else(|| s.strip_prefix("0X"))
            .is_some_and(|digits| {
                !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())
            }),
        _ => false,
    }
}

/// The fields of a result that only some stages answer, each with the
/// stages that answer it.
const STAGE_FIELDS: &[(&str, &[Stage])] = &[
    ("select", &[Stage::Plan]),
    ("options", &[Stage::Configure]),
    ("expect", &[Stage::Configure]),
    ("record", &[Stage::Configure, Stage::Embed]),
    ("embed", &[Stage::Embed]),
];

/// Whether `result` sets the stage field `field` of [`STAGE_FIELDS`].
fn answers(result: &HookResult, field: &str) -> bool {
    match field {
        "select" => result.select.is_some(),
        "options" => result.options.is_some(),
        "expect" => result.expect.is_some(),
        "record" => result.record.is_some(),
        "embed" => result.embed.is_some(),
        _ => false,
    }
}

/// The checks of every stage's result, in this order: its
/// `schema_version`, no field of another stage, warnings and errors within
/// [`TEXT_LIMIT`] and without control characters (`plugin.hook_failed`),
/// and no `errors` (`plugin.hook_rejected`).
pub(crate) fn check_frame(plugin: &Plugin, stage: Stage, result: &HookResult) -> Result<()> {
    let failed = |why: String| hook_failed(plugin, stage, why);
    if result.schema_version != HOOK_SCHEMA_VERSION {
        return Err(failed(format!(
            "result.json has schema_version {}, not {HOOK_SCHEMA_VERSION}",
            result.schema_version
        )));
    }
    if let Some((field, stages)) = STAGE_FIELDS
        .iter()
        .find(|(field, stages)| !stages.contains(&stage) && answers(result, field))
    {
        let names: Vec<&str> = stages.iter().map(|s| s.as_str()).collect();
        let who = match names.as_slice() {
            [one] => format!("the {one} hook answers"),
            many => format!("the {} hooks answer", many.join(" and ")),
        };
        return Err(failed(format!("it answered {field}, which only {who}")));
    }
    let mut problems: Vec<String> = Vec::new();
    for (what, texts) in [("warning", &result.warnings), ("error", &result.errors)] {
        problems.extend(texts.iter().filter_map(|t| text_problem(what, t)));
    }
    if !problems.is_empty() {
        return Err(failed(problems.join("; ")));
    }
    if !result.errors.is_empty() {
        return Err(hook_rejected(plugin, &result.errors));
    }
    Ok(())
}

/// The problem of a result's `record` larger than [`RECORD_LIMIT`].
pub(crate) fn record_problem(result: &HookResult) -> Result<Option<String>> {
    let Some(record) = &result.record else {
        return Ok(None);
    };
    let size = serde_json::to_vec(record)?.len();
    Ok((size > RECORD_LIMIT)
        .then(|| format!("its record is {size} bytes, more than {RECORD_LIMIT}")))
}

/// Checks `result`, the answer of `plugin`'s hook to `context`, against
/// the stage, the plugin's scope and lunar's limits.
fn check_result(
    env: &HookEnv,
    plugin: &Plugin,
    context: &HookContext,
    input: &HookInput,
    result: HookResult,
) -> Result<HookOutput> {
    let stage = input.stage;
    let failed = |why: String| hook_failed(plugin, stage, why);
    check_frame(plugin, stage, &result)?;
    let scope = Scope::of(env.index, plugin);
    // Modules expected not to load silence the stock slot and blocklist
    // checks of every feature: a vendor without features owns none.
    if scope.without_features && result.expect.is_some() {
        return Err(hook_rejected(
            plugin,
            &[
                "a plugin of a vendor without features cannot declare modules expected not to load"
                    .to_string(),
            ],
        ));
    }
    let mut problems: Vec<String> = Vec::new();
    problems.extend(record_problem(&result)?);
    let mut select = Vec::new();
    let mut unserved = Vec::new();
    for id in result.select.iter().flatten() {
        if select.contains(id) {
            continue;
        }
        let vendor = env.index.vendor_of(id);
        if !env.index.features.contains_key(id) {
            problems.push(format!(
                "it selects {}, which is not a feature ID of the vendor source{}",
                display_text(id),
                env.index.target_suffix(id)
            ));
        } else if !scope.may_select(env.index, id) {
            problems.push(format!(
                "it selects {id} of vendor {vendor}, which vendor {} does not require; a vendor's plugin selects features of its own vendor and of the vendors it requires",
                scope.owner.as_deref().unwrap_or("-")
            ));
        } else if let Some(marker) = super::keys::unsafe_marker(env.index, id) {
            problems.push(format!(
                "{} it selects {id}, which only the unsafe key [unsafe] {} = true selects",
                codes::E_UNSAFE_DIRECT,
                marker.key
            ));
        } else if let Some(problem) = binding_problem(env.index, plugin, id, "selects") {
            problems.push(problem);
        } else if let Some(entry) = env.index.vendor_entry_of(id)
            && !entry.serves(input.branch)
        {
            unserved.push(format!(
                "{}: it selects {id} of vendor {}, which does not serve branch {} (it serves {})",
                subject(plugin),
                entry.id(),
                input.branch,
                entry.manifest.branches.join(", ")
            ));
        }
        select.push(id.clone());
    }
    let mut options = BTreeMap::new();
    for (id, values) in result.options.into_iter().flatten() {
        let Some(feature) = context.features.iter().find(|f| f.id == id) else {
            problems.push(format!(
                "it sets options of {}, which is not a planned feature of its scope",
                display_text(&id)
            ));
            continue;
        };
        if let Some(problem) = binding_problem(env.index, plugin, &id, "sets options of") {
            problems.push(problem);
            continue;
        }
        let declared = feature.options.as_ref();
        for (name, value) in &values {
            match declared.and_then(|d| d.get(name)) {
                None => problems.push(format!(
                    "it sets option {} of {id}, which the feature does not declare",
                    display_text(name)
                )),
                Some(option) if !option_fits(&option.kind, value) => problems.push(format!(
                    "it sets option {name} of {id} to {}, which does not fit its type {}",
                    display_text(&value.to_string()),
                    option.kind
                )),
                Some(option)
                    if matches!(option.kind.as_str(), "string" | "enum")
                        && value.as_str().is_some_and(unsafe_option_text) =>
                {
                    problems.push(format!(
                        "it sets option {name} of {id} to {}, which has a control character, $, #, \" or \\; a hook's string or enum value has none of them",
                        display_text(&value.to_string())
                    ));
                }
                Some(_) => {}
            }
        }
        options.insert(id, values);
    }
    if let Some(expect) = &result.expect {
        for item in &expect.modules_not_loaded {
            if let Some(problem) = super::keys::ItemKind::Module.problem(&item.name) {
                problems.push(format!("expect.modules_not_loaded: {problem}"));
            }
            problems.extend(text_problem(
                "expect.modules_not_loaded origin",
                &item.origin,
            ));
        }
        if let Some(log) = &expect.not_loaded_log
            && (log.matches("{name}").count() != 1
                || log.chars().count() > LOG_LIMIT
                || log.chars().any(char::is_control))
        {
            problems.push(format!(
                "expect.not_loaded_log {} must be one line of at most {LOG_LIMIT} characters with exactly one {{name}}",
                display_text(log)
            ));
        }
    }
    if !problems.is_empty() {
        return Err(failed(problems.join("; ")));
    }
    if !unserved.is_empty() {
        return Err(ConfigError::many(unserved)
            .with_code("vendor.branch_unsupported")
            .with_hint("select features of vendors that serve the profile's kernel branch, or add the branch to the vendor's branches")
            .with_next("lunar vendor show")
            .into());
    }
    Ok(HookOutput {
        plugin: plugin.name.clone(),
        from: plugin.origin.label(),
        vendor: scope.owner,
        file: manifest_file(plugin),
        stage,
        select,
        options,
        expect: result.expect,
        record: result.record,
        warnings: result.warnings,
    })
}

/// The build hooks of feature resolution: the hook plugins of the vendor
/// source and the project, found once for the index the resolution reads.
pub enum BuildHooks<'a> {
    /// No hooks at all (a resolution without a project).
    None,
    /// The hook plugins of `project`, found on the first run.
    Project {
        project: &'a Project,
        home: &'a Home,
        lunar_exe: PathBuf,
        bwrap: Option<Bwrap>,
        found: Option<(HookPlugins, Registry)>,
        ran: Vec<(String, String)>,
    },
    /// Given hook plugins and keys (tests and callers that found them).
    Given {
        home: &'a Home,
        plugins: HookPlugins,
        registry: Registry,
        bwrap: Option<Bwrap>,
        ran: Vec<(String, String)>,
    },
}

/// Whether a plugin of `project` or a plugin a vendor of `index` declares
/// may have `requires`: `false` only when every plugin.toml was read from
/// the project or the locked commit and none has the key. A working tree
/// is read only by the full load, with its checks.
fn may_require(project: &Project, index: &VendorIndex) -> bool {
    let Ok(own) = super::own_plugins(project) else {
        return true;
    };
    if own.iter().any(|p| !p.manifest.requires.is_empty())
        || index
            .parts()
            .iter()
            .any(|p| index.dir_of(&p.repo).is_some())
        || index
            .featureless
            .iter()
            .flat_map(|v| &v.plugins)
            .any(|d| !d.manifest.requires.is_empty())
    {
        return true;
    }
    // Each from the repository of the vendor that declares it.
    let Ok(dirs) = super::vendor::declared_dirs(project, index) else {
        return true;
    };
    let Ok(texts) = super::vendor::indexed_texts(index, &dirs) else {
        return true;
    };
    dirs.iter().any(|d| {
        let Some(bytes) = texts.get(&(d.repo.to_string(), d.file.clone())) else {
            return false;
        };
        match toml::from_str::<toml::Table>(&String::from_utf8_lossy(bytes)) {
            Ok(table) => table.contains_key("requires"),
            Err(_) => true,
        }
    })
}

/// The hook plugins and keys of a build of `project` from `index`.
fn load_found(
    project: &Project,
    home: &Home,
    index: &VendorIndex,
) -> Result<(HookPlugins, Registry)> {
    let plugins = HookPlugins::load(project, home, index)?;
    let registry = if plugins.is_empty() || !plugins.working_tree_problems.is_empty() {
        Registry::default()
    } else {
        Registry::for_build(project, index)?
    };
    Ok((plugins, registry))
}

impl<'a> BuildHooks<'a> {
    /// The hooks of a build of `project`: lunar's own executable probes
    /// the sandbox.
    pub fn of_project(project: &'a Project, home: &'a Home) -> BuildHooks<'a> {
        BuildHooks::Project {
            project,
            home,
            lunar_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lunar")),
            bwrap: None,
            found: None,
            ran: Vec::new(),
        }
    }

    /// The project and home of the hooks of a project; `None` for given
    /// hooks or none.
    pub fn project(&self) -> Option<(&'a Project, &'a Home)> {
        match self {
            BuildHooks::Project { project, home, .. } => Some((project, home)),
            BuildHooks::None | BuildHooks::Given { .. } => None,
        }
    }

    /// The plugins whose hooks ran in the stages that [`BuildHooks::run`]
    /// ran so far, as `(name, from)`, each once: what acted on the build.
    pub fn ran(&self) -> &[(String, String)] {
        match self {
            BuildHooks::None => &[],
            BuildHooks::Project { ran, .. } | BuildHooks::Given { ran, .. } => ran,
        }
    }

    /// [`BuildHooks::of_project`] with a known bubblewrap instead of the
    /// probe (tests).
    pub fn of_project_with(
        project: &'a Project,
        home: &'a Home,
        bwrap: Option<Bwrap>,
    ) -> BuildHooks<'a> {
        let mut hooks = BuildHooks::of_project(project, home);
        if let BuildHooks::Project { bwrap: slot, .. } = &mut hooks {
            *slot = bwrap;
        }
        hooks
    }

    /// The hook plugins and keys of the build, found against `index` on
    /// the first call; `None` for [`BuildHooks::None`].
    fn found(&mut self, index: &VendorIndex) -> Result<Option<(&HookPlugins, &Registry)>> {
        match self {
            BuildHooks::None => Ok(None),
            BuildHooks::Project {
                project,
                home,
                found,
                ..
            } => {
                if found.is_none() {
                    *found = Some(load_found(project, home, index)?);
                }
                let (plugins, registry) = found.as_ref().expect("hook plugins found above");
                if let Some(err) = plugins.requires_error() {
                    return Err(err.into());
                }
                Ok(Some((plugins, registry)))
            }
            BuildHooks::Given {
                plugins, registry, ..
            } => {
                if let Some(err) = plugins.requires_error() {
                    return Err(err.into());
                }
                Ok(Some((plugins, registry)))
            }
        }
    }

    /// Fails when a plugin that manages the build cannot run for what it
    /// requires: the check of a build that runs no hook stage. When no
    /// plugin of the project or of a locked vendor has `requires`, the
    /// plugins are not loaded.
    pub fn check_requires(&mut self, index: &VendorIndex) -> Result<()> {
        if let BuildHooks::Project {
            project,
            found: None,
            ..
        } = self
            && !may_require(project, index)
        {
            return Ok(());
        }
        self.found(index).map(|_| ())
    }

    /// The judged `requires` of each plugin whose hooks this build runs
    /// that has some, by name ([`HookPlugins::requires_of`]): those with a
    /// plan or configure hook and the embed plugins `embed` names.
    pub fn requires(
        &mut self,
        index: &VendorIndex,
        embed: &[String],
    ) -> Result<BTreeMap<String, Vec<lunar_plugin_api::Requirement>>> {
        let Some((plugins, _)) = self.found(index)? else {
            return Ok(BTreeMap::new());
        };
        let runs = |name: &str| {
            embed.iter().any(|e| e == name)
                || plugins.plugins.iter().any(|p| {
                    p.plugin.name == name
                        && p.plugin
                            .manifest
                            .hooks
                            .iter()
                            .any(|stage| matches!(stage, Stage::Plan | Stage::Configure))
                })
        };
        Ok(plugins
            .requires
            .iter()
            .filter(|(name, _)| runs(name))
            .map(|(name, judged)| (name.clone(), judged.clone()))
            .collect())
    }

    /// [`HookPlugins::off_lines`] of the build's plugins.
    pub fn off_lines(
        &mut self,
        index: &VendorIndex,
        name: &str,
        active: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<String>> {
        Ok(match self.found(index)? {
            Some((plugins, _)) => plugins.off_lines(index, name, active),
            None => Vec::new(),
        })
    }

    /// [`HookPlugins::embed_assignment`] of the build's plugins, by plugin
    /// name: what `lunar build --plan` checks and the embed stage runs.
    pub fn embed_assignment(
        &mut self,
        index: &VendorIndex,
        targets: &[&str],
    ) -> Result<std::result::Result<EmbedRuns, Vec<String>>> {
        let Some((plugins, _)) = self.found(index)? else {
            return Ok(match targets {
                [] => Ok(Vec::new()),
                _ => Err(vec![format!(
                    "{} have generated entries, and this resolution runs no plugins",
                    targets.join(", ")
                )]),
            });
        };
        Ok(plugins.embed_assignment(index, targets).map(|runs| {
            runs.into_iter()
                .map(|(hooked, ids)| (hooked.plugin.name.clone(), ids))
                .collect()
        }))
    }

    /// What the embed stage of the build runs with: the hook plugins and
    /// keys found against `index`, lunar's executable and the bubblewrap.
    /// `None` for [`BuildHooks::None`].
    pub fn into_embed(mut self, index: &VendorIndex) -> Result<Option<EmbedHooks>> {
        self.found(index)?;
        Ok(match self {
            BuildHooks::None => None,
            BuildHooks::Project {
                lunar_exe,
                bwrap,
                found,
                ..
            } => found.map(|(plugins, registry)| EmbedHooks {
                plugins,
                registry,
                lunar_exe,
                bwrap,
            }),
            BuildHooks::Given {
                plugins,
                registry,
                bwrap,
                ..
            } => Some(EmbedHooks {
                plugins,
                registry,
                lunar_exe: PathBuf::from("lunar"),
                bwrap,
            }),
        })
    }

    /// Runs the hooks of `input.stage` against `index`; nothing when no
    /// plugin has hooks. The plugins that ran are added to
    /// [`BuildHooks::ran`].
    pub fn run(&mut self, index: &VendorIndex, input: &HookInput) -> Result<Vec<HookOutput>> {
        let outputs = self.run_stage(index, input)?;
        if let BuildHooks::Project { ran, .. } | BuildHooks::Given { ran, .. } = self {
            for output in &outputs {
                let pair = (output.plugin.clone(), output.from.clone());
                if !ran.contains(&pair) {
                    ran.push(pair);
                }
            }
        }
        Ok(outputs)
    }

    fn run_stage(&mut self, index: &VendorIndex, input: &HookInput) -> Result<Vec<HookOutput>> {
        match self {
            BuildHooks::None => Ok(Vec::new()),
            BuildHooks::Project {
                project,
                home,
                lunar_exe,
                bwrap,
                found,
                ..
            } => {
                if found.is_none() {
                    *found = Some(load_found(project, home, index)?);
                }
                let (plugins, registry) = found.as_ref().expect("hook plugins found above");
                if let Some(err) = plugins.requires_error() {
                    return Err(err.into());
                }
                if plugins.is_empty() {
                    return Ok(Vec::new());
                }
                let env = HookEnv {
                    home,
                    index,
                    registry,
                    lunar_exe,
                    bwrap: bwrap.clone(),
                };
                run_stage(&env, plugins, input)
            }
            BuildHooks::Given {
                home,
                plugins,
                registry,
                bwrap,
                ..
            } => {
                if let Some(err) = plugins.requires_error() {
                    return Err(err.into());
                }
                if plugins.is_empty() {
                    return Ok(Vec::new());
                }
                let exe = PathBuf::from("lunar");
                let env = HookEnv {
                    home,
                    index,
                    registry,
                    lunar_exe: &exe,
                    bwrap: bwrap.clone(),
                };
                run_stage(&env, plugins, input)
            }
        }
    }
}

/// The hook plugins the embed stage of a build runs with.
#[derive(Debug)]
pub struct EmbedHooks {
    pub plugins: HookPlugins,
    pub registry: Registry,
    pub lunar_exe: PathBuf,
    pub bwrap: Option<Bwrap>,
}

/// A feature as a hook sees it. `options`: at `configure`, the declared
/// options of the feature by name with their types.
pub fn hook_feature(
    index: &VendorIndex,
    id: &str,
    mode: crate::config::FeatureMode,
    replaces_modules: &[String],
    options: Option<BTreeMap<String, lunar_plugin_api::HookOption>>,
) -> HookFeature {
    HookFeature {
        id: id.to_string(),
        vendor: index.vendor_of(id).to_string(),
        mode: mode.as_str().to_string(),
        replaces_modules: replaces_modules.to_vec(),
        options,
        generated: None,
        blobs: None,
    }
}

/// The declared options of `options` as a hook sees them.
pub fn hook_options(
    options: &crate::build::manifest::options::Options,
) -> BTreeMap<String, lunar_plugin_api::HookOption> {
    options
        .list
        .iter()
        .map(|option| {
            (
                option.key.clone(),
                lunar_plugin_api::HookOption {
                    kind: option.spec.kind.as_str().to_string(),
                },
            )
        })
        .collect()
}

/// `plugin <name> (<from>): <warning>`, a hook's warning as lunar shows it.
pub fn warning_line(output: &HookOutput, warning: &str) -> String {
    format!(
        "plugin {} ({}): {}",
        output.plugin,
        output.from,
        display_text(warning)
    )
}

/// What the build hooks expect of a build that a check reads without
/// planning it (`lunar device gaps`): the features the plan hooks select
/// and the modules the configure hooks report as not loaded.
#[derive(Debug, Clone, Default)]
pub struct Expectations {
    pub select: Vec<String>,
    pub not_loaded: crate::build::not_loaded::ModulesNotLoaded,
    pub warnings: Vec<String>,
}

/// Runs the plan hooks on `features`, then the configure hooks on them
/// plus what the plan hooks selected; the options the configure hooks set
/// are not applied. `features` hold the features of the check, each with
/// its declared options (only `configure` passes them on).
pub fn expectations(
    hooks: &mut BuildHooks,
    index: &VendorIndex,
    input: &HookInput,
) -> Result<Expectations> {
    let mut found = Expectations::default();
    let planned: Vec<HookFeature> = input
        .features
        .iter()
        .map(|f| HookFeature {
            options: None,
            ..f.clone()
        })
        .collect();
    let plan = hooks.run(
        index,
        &HookInput {
            stage: Stage::Plan,
            features: &planned,
            ..*input
        },
    )?;
    let mut features: Vec<HookFeature> = input.features.to_vec();
    for output in &plan {
        found
            .warnings
            .extend(output.warnings.iter().map(|w| warning_line(output, w)));
        for id in &output.select {
            if found.select.contains(id) || features.iter().any(|f| &f.id == id) {
                continue;
            }
            found.select.push(id.clone());
            // The declared options with the enable defaults of the
            // feature's manifest, as the build reads them.
            let parsed = match index.features.get(id) {
                Some(f) => Some(crate::build::manifest::parse(
                    f,
                    crate::build::manifest::vendor_in(index, id),
                    &mut Vec::new(),
                )?),
                None => None,
            };
            let options = parsed
                .as_ref()
                .and_then(|p| p.options.as_ref())
                .map(hook_options)
                .unwrap_or_default();
            let replaces = parsed.map(|p| p.replaced_modules()).unwrap_or_default();
            features.push(hook_feature(
                index,
                id,
                crate::config::FeatureMode::Builtin,
                &replaces,
                Some(options),
            ));
        }
    }
    let configure = hooks.run(
        index,
        &HookInput {
            stage: Stage::Configure,
            features: &features,
            ..*input
        },
    )?;
    for output in &configure {
        found
            .warnings
            .extend(output.warnings.iter().map(|w| warning_line(output, w)));
    }
    found.not_loaded = crate::build::not_loaded::ModulesNotLoaded::of(&configure);
    Ok(found)
}

/// Helpers of the tests that run build hooks.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::fs;

    /// The fixture of the vendor's module blocklist plugin.
    pub(crate) fn blocklist_plugin_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/vendor-v2/plugins/module-blocklist")
    }

    /// The bubblewrap of PATH for the sandbox tests; without one the test
    /// fails, or is skipped (`None`) when `LUNAR_TEST_SKIP_SANDBOX=1`.
    pub(crate) fn bwrap(test: &str) -> Option<Bwrap> {
        let program = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(sandbox::BWRAP))
                .find(|p| p.is_file())
        });
        match program {
            Some(program) => {
                let help = std::process::Command::new(&program).arg("--help").output();
                let disable_userns = help.is_ok_and(|out| {
                    String::from_utf8_lossy(&out.stdout).contains("--disable-userns")
                });
                Some(Bwrap {
                    program,
                    disable_userns,
                })
            }
            None if std::env::var("LUNAR_TEST_SKIP_SANDBOX").as_deref() == Ok("1") => {
                eprintln!("{test}: skipped: bwrap is not in PATH and LUNAR_TEST_SKIP_SANDBOX=1");
                None
            }
            None => panic!(
                "{test} tests the hook sandbox and needs bubblewrap (bwrap in PATH); install it, or set LUNAR_TEST_SKIP_SANDBOX=1 to skip the sandbox tests"
            ),
        }
    }

    /// The plugin in `dir`, as one of the project's.
    pub(crate) fn project_plugin(dir: &Path) -> Plugin {
        let text = fs::read_to_string(dir.join(super::super::MANIFEST_FILE)).unwrap();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let manifest = super::super::discover::check_named(dir, &name, &text).unwrap();
        Plugin {
            name,
            dir: std::path::absolute(dir).unwrap(),
            manifest,
            manifest_text: text,
            origin: Origin::Project,
            extracted: None,
        }
    }

    /// The keys of the plugins in `dirs`, as the project's.
    pub(crate) fn registry(dirs: &[PathBuf]) -> Registry {
        let plugins: Vec<(Manifest, super::super::keys::KeySource)> = dirs
            .iter()
            .map(|dir| {
                let plugin = project_plugin(dir);
                let source = super::super::keys::KeySource {
                    plugin: plugin.name.clone(),
                    from: Origin::Project.label(),
                    commit: None,
                    dir: plugin.dir.display().to_string(),
                    vendor: None,
                };
                (plugin.manifest, source)
            })
            .collect();
        Registry::of(&plugins).unwrap()
    }

    /// The build hooks of the plugins in `dirs`, as the project's; none
    /// when the sandbox tests are skipped (`bwrap` is `None`).
    pub(crate) fn hooks<'a>(
        home: &'a Home,
        dirs: &[PathBuf],
        bwrap: Option<Bwrap>,
    ) -> BuildHooks<'a> {
        if bwrap.is_none() {
            return BuildHooks::None;
        }
        BuildHooks::Given {
            home,
            plugins: HookPlugins::of(
                dirs.iter()
                    .map(|dir| HookPlugin {
                        plugin: project_plugin(dir),
                        problem: None,
                    })
                    .collect(),
            ),
            registry: registry(dirs),
            bwrap,
            ran: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn a_project_plugin_reads_data_at_the_roots_of_every_repository_from_its_own() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[("lunar-x", "oems/x", &["lunar"])]);
        crate::build::index::test_add_repository(
            &mut index,
            "acme",
            "acme",
            &[("acme-oem", "acme/oem", &["acme"])],
        );
        let scope = Scope {
            owner: None,
            vendors: None,
            selects: None,
            without_features: false,
        };
        // Each vendor with its repository: the root of acme's root vendor
        // is the root of acme's repository, not lunar's.
        let dirs = scope_dirs(&index, &scope);
        let dirs: Vec<(&str, &str, &str)> = dirs
            .iter()
            .map(|(v, r, d)| (v.as_str(), r.as_str(), d.as_str()))
            .collect();
        assert_eq!(
            dirs,
            [
                (LUNAR_VENDOR, LUNAR_VENDOR, ""),
                ("lunar-x", LUNAR_VENDOR, "oems/x"),
                ("acme", "acme", ""),
                ("acme-oem", "acme", "acme/oem"),
            ]
        );
    }

    #[test]
    fn a_scope_of_all_vendors_is_every_vendor_with_features() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[("lunar-x", "oems/x", &["lunar"])]);
        crate::build::index::test_add_repository(&mut index, "acme", "acme", &[]);
        let all = Scope {
            owner: None,
            vendors: None,
            selects: None,
            without_features: false,
        };
        let every: Vec<String> = index.vendors.iter().map(|v| v.id().to_string()).collect();
        assert_eq!(every, [LUNAR_VENDOR, "lunar-x", "acme"]);
        assert_eq!(all.seen_in(&index), every);
        assert_eq!(all.selects_in(&index), every);
        let none = Scope {
            vendors: Some(Vec::new()),
            selects: Some(Vec::new()),
            ..all
        };
        assert!(none.seen_in(&index).is_empty() && none.selects_in(&index).is_empty());
    }

    #[test]
    fn plan_selects_its_own_feature_and_names_an_absent_vendor() {
        let root = hook_tree("absent-select");
        bind(&root, "core/a", "hook-fixture");
        let mut index = VendorIndex::from_dir(&root).unwrap();
        assert!(
            index
                .vendor_by_id(LUNAR_VENDOR)
                .unwrap()
                .manifest
                .required()
                .next()
                .is_none()
        );
        index
            .absent
            .push(crate::build::vendor_manifest::AbsentVendor {
                id: "lunar-beta".into(),
                namespace: "oems/beta".into(),
                declared_by: vec!["lunar".into()],
            });
        let home = Home::new(root.join("home"));
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("lunar"),
            bwrap: None,
        };
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("probe"),
            branch: "android16-6.12",
            device: None,
            keys: &keys,
            features: &[],
            sets: &[],
            groups: &[],
        };
        let plugin = vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR);
        let context = context_for(&env, &plugin, &input).unwrap();
        let select = |id: &str| {
            check_result(
                &env,
                &plugin,
                &context,
                &input,
                HookResult {
                    schema_version: HOOK_SCHEMA_VERSION,
                    select: Some(vec![id.to_string()]),
                    ..HookResult::default()
                },
            )
        };
        assert_eq!(select("core/a").unwrap().select, ["core/a"]);
        let err = select("oems/beta/x").unwrap_err().to_string();
        assert!(
            err.contains("vendor lunar-beta is not loaded (optional for vendor lunar)"),
            "{err}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn manifest(extra: &str) -> Result<Manifest, String> {
        let text = format!("name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\n{extra}");
        super::super::discover::check(Path::new("plugins/probe"), &text)
            .map_err(|err| format!("{err:#}"))
    }

    #[test]
    fn hooks_need_an_entry_and_the_sandbox() {
        let ok = manifest("hooks = [\"plan\", \"configure\"]\n\n[entry]\nexec = [\"run.sh\"]\n")
            .unwrap();
        assert_eq!(
            ok.hooks,
            [
                lunar_plugin_api::Stage::Plan,
                lunar_plugin_api::Stage::Configure
            ]
        );
        let twice = manifest("hooks = [\"plan\", \"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n");
        assert!(
            twice
                .unwrap_err()
                .contains("hooks lists plan more than once")
        );
        for permission in ["network", "host"] {
            let err = manifest(&format!(
                "hooks = [\"plan\"]\npermission = \"{permission}\"\n\n[entry]\nexec = [\"run.sh\"]\n"
            ))
            .unwrap_err();
            assert!(
                err.contains("a plugin with hooks has permission \"sandbox\""),
                "{err}"
            );
        }
        let err = manifest(
            "hooks = [\"plan\"]\ntable = \"t\"\n\n[keys]\n\"t.k\" = { type = \"bool\", description = \"d\", since = \"1.0.0\" }\n",
        )
        .unwrap_err();
        assert!(err.contains("hooks needs an [entry]"), "{err}");
        assert!(manifest("hooks = [\"build\"]\n\n[entry]\nexec = [\"run.sh\"]\n").is_err());
    }

    #[test]
    fn data_directories_are_one_name_each_and_need_hooks() {
        let ok = manifest(
            "data = [\"lists\", \"x-y_2\"]\nhooks = [\"configure\"]\n\n[entry]\nexec = [\"run.sh\"]\n",
        )
        .unwrap();
        assert_eq!(ok.data, ["lists", "x-y_2"]);
        for bad in [".", "..", "a/b", "", "Big", "-x", "1x", "include", "allow"] {
            let err = manifest(&format!(
                "data = [{bad:?}]\nhooks = [\"configure\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
            ))
            .unwrap_err();
            assert!(err.contains("data entry"), "{bad}: {err}");
        }
        let err = manifest("data = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n").unwrap_err();
        assert!(err.contains("data needs hooks"), "{err}");
    }

    const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

    /// A vendor tree: the root vendor `lunar` with feature `core/a` and the
    /// plugin `plugins/probe` (data `lists`), its member `lunar-x` in
    /// `oems/x` (requires lunar) with the plugin `oems/x/plugins/xprobe`
    /// (data `lists`), and `files` on top.
    fn data_tree(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("lunar-hook-data-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}\n[license]\nspdx = \"GPL-2.0-only\"\n"
            )
        };
        let plugin = |name: &str| {
            format!(
                "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"configure\"]\ndata = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
            )
        };
        let base = [
            (
                "vendor.toml".to_string(),
                vendor_toml(
                    "lunar",
                    "",
                    "members = [\"oems/x\"]\nplugins = [\"plugins/probe\"]\n",
                ),
            ),
            (
                "oems/x/vendor.toml".to_string(),
                vendor_toml(
                    "lunar-x",
                    "oems/x",
                    "requires = [\"lunar\"]\nplugins = [\"oems/x/plugins/xprobe\"]\n",
                ),
            ),
            ("plugins/probe/plugin.toml".to_string(), plugin("probe")),
            (
                "oems/x/plugins/xprobe/plugin.toml".to_string(),
                plugin("xprobe"),
            ),
            ("core/a/manifest.toml".to_string(), FEATURE.to_string()),
        ];
        let extra = files.iter().map(|(p, t)| (p.to_string(), t.to_string()));
        for (path, text) in base.into_iter().chain(extra) {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    fn vendor_plugin(root: &Path, path: &str, owner: &str) -> Plugin {
        let dir = root.join(path);
        let text = std::fs::read_to_string(dir.join(super::super::MANIFEST_FILE)).unwrap();
        super::super::discover::parse(
            &dir,
            text,
            Origin::Vendor {
                id: LUNAR_VENDOR.to_string(),
                owner: owner.to_string(),
                url: "https://example.com/v.git".to_string(),
                path: path.to_string(),
                commit: "0".repeat(40),
            },
        )
        .unwrap()
    }

    fn commit_all(root: &Path) -> String {
        let tmp = std::env::temp_dir();
        let git = |args: &[&str]| crate::infra::git::run_in(&tmp, root, args).unwrap();
        git(&["init", "-q"]);
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "tree",
        ]);
        git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    #[test]
    fn data_directories_are_read_from_the_vendors_of_the_scope_and_hold_no_features() {
        let root = data_tree(
            "scope",
            &[
                ("lists/b.toml", "description = \"b\"\nmodules = [\"m\"]\n"),
                ("lists/a.toml", "description = \"a\"\n"),
                ("lists/notes.txt", "not data"),
                ("lists/deeper/c.toml", "x = 1\n"),
                ("oems/x/lists/x.toml", "n = 2\n"),
                ("oems/x/b/manifest.toml", FEATURE),
            ],
        );
        let tmp = std::env::temp_dir();
        let commit = commit_all(&root);
        for index in [
            VendorIndex::from_dir(&root).unwrap(),
            VendorIndex::from_commit(&tmp, &root, &commit).unwrap(),
        ] {
            let mut dirs: Vec<(&str, &str, &str)> = index
                .data_dirs
                .iter()
                .map(|d| (d.plugin.as_str(), d.vendor.as_str(), d.dir.as_str()))
                .collect();
            dirs.sort();
            assert_eq!(
                dirs,
                [
                    ("probe", "lunar", "lists"),
                    ("probe", "lunar-x", "oems/x/lists"),
                    ("xprobe", "lunar-x", "oems/x/lists"),
                ]
            );
            assert!(index.problems.is_empty(), "{:?}", index.problems);
            // The root vendor's plugin sees lunar and lunar-x, which requires it.
            let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
            let scope = Scope::of(&index, &probe);
            assert_eq!(scope.vendors.as_deref().unwrap(), ["lunar", "lunar-x"]);
            let data = read_data(&index, &probe, &scope).unwrap();
            let got: Vec<(&str, &str, &str)> = data
                .iter()
                .map(|d| (d.vendor.as_str(), d.dir.as_str(), d.file.as_str()))
                .collect();
            assert_eq!(
                got,
                [
                    ("lunar", "lists", "lists/a.toml"),
                    ("lunar", "lists", "lists/b.toml"),
                    ("lunar-x", "lists", "lists/x.toml"),
                ]
            );
            assert_eq!(data[1].value["modules"], serde_json::json!(["m"]));
            // The member's plugin sees only its own vendor: nothing requires it.
            let xprobe = vendor_plugin(&root, "oems/x/plugins/xprobe", "lunar-x");
            let scope = Scope::of(&index, &xprobe);
            assert_eq!(scope.vendors.as_deref().unwrap(), ["lunar-x"]);
            assert!(scope.may_select(&index, "core/a"));
            let data = read_data(&index, &xprobe, &scope).unwrap();
            assert_eq!(data.len(), 1);
            assert_eq!(data[0].file, "lists/x.toml");
            assert!(!scope.sees_feature(&index, "core/a"));
            // The root vendor's plugin sees the member's feature but may
            // not select it: selection goes downwards only.
            let scope = Scope::of_vendor(&index, LUNAR_VENDOR);
            assert!(scope.sees_feature(&index, "oems/x/b"));
            assert!(!scope.may_select(&index, "oems/x/b"));
            assert!(scope.may_select(&index, "core/a"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_data_uses_the_locked_listing_despite_a_replacement_commit() {
        let root = data_tree("replacement", &[("lists/original.toml", "n = 1\n")]);
        let locked = commit_all(&root);
        std::fs::remove_file(root.join("lists/original.toml")).unwrap();
        std::fs::write(root.join("lists/replacement.toml"), "n = 2\n").unwrap();
        let replacement = commit_all(&root);
        let tmp = std::env::temp_dir();
        crate::infra::git::run_in(&tmp, &root, &["replace", &locked, &replacement]).unwrap();
        let index = VendorIndex::from_commit(&tmp, &root, &locked).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let data = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].file, "lists/original.toml");
        assert_eq!(data[0].value["n"], 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_data_directory_behind_a_link_gives_the_hook_no_file() {
        let root = data_tree("link", &[("oems/x/lists/x.toml", "n = 2\n")]);
        let outside = root.with_extension("outside");
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.toml"), "token = \"not-a-secret\"\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("lists")).unwrap();
        // The root itself may be a link, as CI links the vendor clone.
        let linked_root = root.with_extension("root");
        let _ = std::fs::remove_file(&linked_root);
        std::os::unix::fs::symlink(&root, &linked_root).unwrap();
        for tree in [&root, &linked_root] {
            let index = VendorIndex::from_dir(tree).unwrap();
            assert!(index.list_dir("lists").unwrap().is_empty());
            let probe = vendor_plugin(tree, "plugins/probe", LUNAR_VENDOR);
            let data = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap();
            let got: Vec<(&str, &str)> = data
                .iter()
                .map(|d| (d.vendor.as_str(), d.file.as_str()))
                .collect();
            assert_eq!(got, [("lunar-x", "lists/x.toml")]);
        }
        let _ = std::fs::remove_file(&linked_root);
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Gives `index` the vendor without features `extras`, whose
    /// vendor.toml has `requires` and declares the plugin of `plugin`, and
    /// which the vendors `requirers` of the index require directly.
    fn attach_extras(index: &mut VendorIndex, requires: &str, requirers: &[&str], plugin: &Plugin) {
        let manifest = crate::build::vendor_manifest::VendorManifest::parse(&format!(
            "schema = 1\nid = \"extras\"\nname = \"Extras\"\nvisibility = \"public\"\n{requires}plugins = [\"tools/{}\"]\n\n[license]\nspdx = \"Apache-2.0\"\n",
            plugin.name
        ))
        .unwrap();
        for vendor in requirers {
            index
                .plugin_vendor_deps
                .push(crate::build::vendor_manifest::PluginVendorDep {
                    id: "extras".to_string(),
                    optional: false,
                    declared_by: vendor.to_string(),
                });
        }
        index
            .featureless
            .push(crate::build::vendor_graph::FeaturelessVendor {
                id: "extras".to_string(),
                url: "https://example.com/extras.git".to_string(),
                commit: "1".repeat(40),
                manifest,
                plugins: vec![super::super::vendor::Declared {
                    from: "vendor:extras".to_string(),
                    vendor: "extras".to_string(),
                    path: format!("tools/{}", plugin.name),
                    commit: "1".repeat(40),
                    manifest: plugin.manifest.clone(),
                    text: plugin.manifest_text.clone(),
                }],
                absent: Vec::new(),
            });
    }

    /// The plugin at `path` of `root` as a plugin of the vendor without
    /// features `extras`.
    fn extras_plugin(root: &Path, path: &str) -> Plugin {
        let dir = root.join(path);
        let text = std::fs::read_to_string(dir.join(super::super::MANIFEST_FILE)).unwrap();
        super::super::discover::parse(
            &dir,
            text,
            Origin::Vendor {
                id: "extras".to_string(),
                owner: "extras".to_string(),
                url: "https://example.com/extras.git".to_string(),
                path: path.to_string(),
                commit: "1".repeat(40),
            },
        )
        .unwrap()
    }

    #[test]
    fn a_vendor_without_features_sees_its_requirers_and_selects_what_it_requires() {
        let root = data_tree(
            "featureless-scope",
            &[
                ("lists/root.toml", "n = 1\n"),
                ("oems/x/lists/x.toml", "n = 2\n"),
                ("oems/x/b/manifest.toml", FEATURE),
            ],
        );
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let extras = extras_plugin(&root, "plugins/probe");
        attach_extras(
            &mut index,
            "requires = [\"lunar\"]\n",
            &["lunar-x"],
            &extras,
        );
        let scope = Scope::of(&index, &extras);
        assert!(scope.without_features);
        assert!(scope.sees("lunar-x") && !scope.sees("lunar"));
        assert!(scope.may_select(&index, "core/a"));
        assert!(!scope.may_select(&index, "oems/x/b"));
        assert!(!scope.acts_on_no_vendor());
        assert_eq!(acts_on_no_vendor(&index, &extras), None);
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let features = [
            feature("core/a", "lunar", &[]),
            feature("oems/x/b", "lunar-x", &[]),
        ];
        let group = |id: &str, vendor: &str| HookGroup {
            id: id.to_string(),
            vendor: vendor.to_string(),
            ..HookGroup::default()
        };
        // A group of the member, one of the root and one of a source
        // repository vendor that the profile uses besides.
        let groups = [
            group("oems/x/groups/w", "lunar-x"),
            group("groups/root", "lunar"),
            group("groups/demo/wifi", "qcom"),
        ];
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &features,
            sets: &[],
            groups: &groups,
        };
        let context = context_for(&env, &extras, &input).unwrap();
        let ids: Vec<&str> = context.features.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["oems/x/b"]);
        let data: Vec<(&str, &str)> = context
            .data
            .iter()
            .map(|d| (d.vendor.as_str(), d.file.as_str()))
            .collect();
        assert_eq!(data, [("lunar-x", "lists/x.toml")]);
        let seen: Vec<&str> = context
            .groups
            .as_ref()
            .unwrap()
            .iter()
            .map(|g| g.id.as_str())
            .collect();
        assert_eq!(seen, ["oems/x/groups/w"]);
        // A plugin of the lunar repository keeps every group.
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let context = context_for(&env, &probe, &input).unwrap();
        assert_eq!(context.groups.as_ref().unwrap().len(), 3);
        // Without a requirer its hooks act on no vendor.
        let mut alone = VendorIndex::from_dir(&root).unwrap();
        attach_extras(&mut alone, "requires = [\"lunar\"]\n", &[], &extras);
        assert!(Scope::of(&alone, &extras).acts_on_no_vendor());
        assert_eq!(
            acts_on_no_vendor(&alone, &extras).as_deref(),
            Some(
                "plugin probe (vendor:extras) acts on no vendor: no loaded vendor requires extras; its hooks do not run"
            )
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_of_a_vendor_without_features_cannot_expect_modules_not_to_load() {
        let root = data_tree("featureless-expect", &[]);
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let extras = extras_plugin(&root, "plugins/probe");
        attach_extras(&mut index, "requires = [\"lunar\"]\n", &["lunar"], &extras);
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let input = HookInput {
            stage: Stage::Configure,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &[],
            sets: &[],
            groups: &[],
        };
        let result: HookResult = serde_json::from_str(
            r#"{"schema_version": 2, "expect": {"modules_not_loaded": [{"name": "rdbg_x", "origin": "profile"}]}}"#,
        )
        .unwrap();
        let context = context_for(&env, &extras, &input).unwrap();
        let err = check_result(&env, &extras, &context, &input, result.clone()).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.hook_rejected")
        );
        assert!(
            format!("{err:#}").contains(
                "a plugin of a vendor without features cannot declare modules expected not to load"
            ),
            "{err:#}"
        );
        // The lunar repository's plugins keep the channel.
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let context = context_for(&env, &probe, &input).unwrap();
        let output = check_result(&env, &probe, &context, &input, result).unwrap();
        assert!(output.expect.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_data_directory_in_another_vendors_directory_is_not_read() {
        // A member at the top of the repository, whose directory has the
        // name of the data directory; it does not require the vendor.
        let root =
            std::env::temp_dir().join(format!("lunar-hook-data-member-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in [
            (
                "vendor.toml",
                "schema = 1\nid = \"lunar\"\nname = \"L\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nmembers = [\"acme\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
            ),
            (
                "acme/vendor.toml",
                "schema = 1\nid = \"lunar-acme\"\nname = \"A\"\nnamespace = \"acme\"\nvisibility = \"private\"\nbranches = [\"*\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
            ),
            ("acme/keys.toml", "secret = \"member data\"\n"),
            ("core/a/manifest.toml", FEATURE),
            (
                "plugins/probe/plugin.toml",
                "name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"configure\"]\ndata = [\"acme\"]\n\n[entry]\nexec = [\"run.sh\"]\n",
            ),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let extras = extras_plugin(&root, "plugins/probe");
        attach_extras(&mut index, "requires = [\"lunar\"]\n", &["lunar"], &extras);
        let err = read_data(&index, &extras, &Scope::of(&index, &extras)).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("E-VENDOR acme/ is a data directory of plugin probe at the root of vendor lunar, but it lies in the directory of vendor lunar-acme"),
            "{text}"
        );
        assert!(!text.contains("member data"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_working_tree_data_file_with_a_link_or_a_name_not_utf8_is_not_read() {
        use std::os::unix::ffi::OsStrExt as _;
        let outside =
            std::env::temp_dir().join(format!("lunar-hook-data-outside-{}", std::process::id()));
        std::fs::write(&outside, "token = \"not-a-secret\"\n").unwrap();
        let root = data_tree("link-file", &[("oems/x/lists/x.toml", "n = 2\n")]);
        std::os::unix::fs::symlink(&outside, root.join("oems/x/lists/y.toml")).unwrap();
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let err = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("E-VENDOR oems/x/lists/y.toml is a symbolic link"),
            "{text}"
        );
        assert!(!text.contains("not-a-secret"), "{text}");
        let root = data_tree("utf8-name", &[("oems/x/lists/x.toml", "n = 2\n")]);
        std::fs::write(
            root.join("oems/x/lists")
                .join(std::ffi::OsStr::from_bytes(b"bad\xff.toml")),
            "n = 3\n",
        )
        .unwrap();
        let index = VendorIndex::from_dir(&root).unwrap();
        let err = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("E-VENDOR oems/x/lists/ holds a file whose name is not UTF-8"),
            "{err:#}"
        );
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_key_of_a_vendor_without_features_selects_only_what_it_requires_without_optional() {
        let root = data_tree("featureless-keys", &[]);
        let extras = extras_plugin(&root, "plugins/probe");
        let key = |key: &str| {
            let manifest: Manifest = toml::from_str(&format!(
                "name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\ntable = \"fx\"\n\n[keys.\"{key}\"]\ntype = \"bool\"\ndescription = \"K\"\nsince = \"1.0.0\"\nselects = [\"core/a\"]\n"
            ))
            .unwrap();
            let source = super::super::keys::KeySource {
                plugin: "probe".to_string(),
                from: "vendor:extras".to_string(),
                commit: None,
                dir: "tools/probe".to_string(),
                vendor: Some("extras".to_string()),
            };
            Registry::of(&[(manifest, source)]).unwrap()
        };
        let checked = |requires: &str, name: &str| {
            let mut index = VendorIndex::from_dir(&root).unwrap();
            attach_extras(&mut index, requires, &["lunar"], &extras);
            key(name)
                .check_selects(&index)
                .map_err(|e| e.problems.join("; "))
        };
        checked("requires = [\"lunar\"]\n", "fx.on").unwrap();
        let err = checked(
            "requires = [{ id = \"lunar\", namespace = \"\", optional = true }]\n",
            "fx.on",
        )
        .unwrap_err();
        assert!(err.contains("requires only as optional"), "{err}");
        let err = checked("", "fx.on").unwrap_err();
        assert!(
            err.contains("which vendor extras does not require"),
            "{err}"
        );
        let err = checked("requires = [\"lunar\"]\n", "unsafe.force").unwrap_err();
        assert!(
            err.contains(
                "vendor extras has no features, so an unsafe key of its plugins selects none"
            ),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_feature_in_a_data_directory_is_a_vendor_error() {
        let root = data_tree("feature", &[("oems/x/lists/q/manifest.toml", FEATURE)]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let problems: Vec<_> = index
            .problems
            .iter()
            .filter(|p| p.code == codes::E_VENDOR)
            .collect();
        assert_eq!(problems.len(), 1, "{:?}", index.problems);
        assert!(
            problems[0]
                .message
                .contains("oems/x/lists/ is a data directory"),
            "{}",
            problems[0].message
        );
        // The feature stays indexed, and a hook will not read its directory.
        assert!(index.features.contains_key("oems/x/lists/q"));
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let err = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap_err();
        assert!(format!("{err:#}").contains(codes::E_VENDOR), "{err:#}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn data_files_that_do_not_parse_or_are_too_large_are_errors() {
        let root = data_tree("bad", &[("lists/bad.toml", "ok = 1\nbroken = [\n")]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let scope = Scope::of(&index, &probe);
        let err = read_data(&index, &probe, &scope).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("config.invalid")
        );
        assert!(format!("{err:#}").contains("lists/bad.toml:2"), "{err:#}");
        let _ = std::fs::remove_dir_all(&root);

        let big = format!("x = \"{}\"\n", "a".repeat(MAX_DATA_FILE as usize));
        let root = data_tree("big", &[("lists/big.toml", &big)]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let err = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap_err();
        assert!(
            format!("{err:#}").contains("larger than 1024 KiB"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&root);

        let many: Vec<(String, String)> = (0..=MAX_DATA_FILES)
            .map(|i| (format!("lists/f{i:03}.toml"), String::new()))
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        let root = data_tree("many", &refs);
        let index = VendorIndex::from_dir(&root).unwrap();
        let err = read_data(&index, &probe, &Scope::of(&index, &probe)).unwrap_err();
        assert!(
            format!("{err:#}").contains("more than 256 files"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- the runner ----

    fn workspace() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn test_bwrap(test: &str) -> Option<Bwrap> {
        super::testing::bwrap(test)
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }

    const UNSAFE_FEATURE: &str = "name = \"U\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[unsafe]\nkey = \"force\"\neffects = [\"module_versions_ignored\"]\n";

    /// A vendor tree for the runner: the root vendor `lunar` (branches
    /// android14-6.1 and android16-6.12) with the features `core/a` and
    /// `core/u` (marked `[unsafe]`) and the plugin `plugins/hook-fixture`
    /// (a copy of the fixture), and its member `lunar-x` (requires lunar)
    /// with the feature `oems/x/b`.
    /// Make feature `id` of the vendor tree `root` name `plugin`.
    fn bind(root: &Path, id: &str, plugin: &str) {
        let file = root.join(id).join(crate::build::feature::MANIFEST_FILE);
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("plugin = \"{plugin}\"\n{text}")).unwrap();
    }

    fn hook_tree(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("lunar-hook-run-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\n{extra}\n[license]\nspdx = \"GPL-2.0-only\"\n"
            )
        };
        for (path, text) in [
            (
                "vendor.toml",
                vendor_toml(
                    "lunar",
                    "",
                    "branches = [\"android14-6.1\", \"android16-6.12\"]\nmembers = [\"oems/x\"]\nplugins = [\"plugins/hook-fixture\"]\n",
                ),
            ),
            (
                "oems/x/vendor.toml",
                vendor_toml(
                    "lunar-x",
                    "oems/x",
                    "branches = [\"android14-6.1\"]\nrequires = [\"lunar\"]\n",
                ),
            ),
            ("core/a/manifest.toml", FEATURE.to_string()),
            ("core/a/README.md", "# A\n\nA hook fixture.\n".to_string()),
            ("core/u/manifest.toml", UNSAFE_FEATURE.to_string()),
            (
                "core/u/README.md",
                "# U\n\nAn unsafe hook fixture.\n".to_string(),
            ),
            ("oems/x/b/manifest.toml", FEATURE.to_string()),
            ("oems/x/b/README.md", "# B\n\nA hook fixture.\n".to_string()),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        copy_dir(
            &workspace().join("tests/fixtures/hook-plugins/hook-fixture"),
            &root.join("plugins/hook-fixture"),
        );
        root
    }

    fn answer(root: &Path, file: &str, text: &str) {
        std::fs::write(root.join("plugins/hook-fixture/answers").join(file), text).unwrap();
    }

    fn feature(id: &str, vendor: &str, options: &[(&str, &str)]) -> HookFeature {
        HookFeature {
            id: id.to_string(),
            vendor: vendor.to_string(),
            mode: "builtin".to_string(),
            replaces_modules: Vec::new(),
            options: (!options.is_empty()).then(|| {
                options
                    .iter()
                    .map(|(name, kind)| {
                        (
                            name.to_string(),
                            lunar_plugin_api::HookOption {
                                kind: kind.to_string(),
                            },
                        )
                    })
                    .collect()
            }),
            ..HookFeature::default()
        }
    }

    /// One hook run of the fixture in `root` (after writing its answers),
    /// the plugin read anew so that its content key follows the files.
    fn run_fixture(
        root: &Path,
        bwrap: &Bwrap,
        stage: Stage,
        branch: &str,
        features: &[HookFeature],
    ) -> Result<Vec<HookOutput>> {
        run_fixture_in(root, &root.join("home"), bwrap, stage, branch, features)
    }

    /// [`run_fixture`] with LUNAR_HOME `home`.
    fn run_fixture_in(
        root: &Path,
        home: &Path,
        bwrap: &Bwrap,
        stage: Stage,
        branch: &str,
        features: &[HookFeature],
    ) -> Result<Vec<HookOutput>> {
        let index = VendorIndex::from_dir(root).unwrap();
        let registry = Registry::default();
        let home = Home::new(home);
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: Some(bwrap.clone()),
        };
        let plugins = HookPlugins::of(vec![HookPlugin {
            plugin: vendor_plugin(root, "plugins/hook-fixture", LUNAR_VENDOR),
            problem: None,
        }]);
        let keys = CheckedKeys::default();
        run_stage(
            &env,
            &plugins,
            &HookInput {
                stage,
                profile: Some("p"),
                branch,
                device: None,
                keys: &keys,
                features,
                sets: &[],
                groups: &[],
            },
        )
    }

    fn failure(result: Result<Vec<HookOutput>>) -> (Option<&'static str>, String, u8) {
        let err = result.unwrap_err();
        let report = crate::infra::error::error_report(&err);
        (
            crate::infra::error::explicit_code(&err),
            format!("{err:#}"),
            report.exit_code,
        )
    }

    #[test]
    fn the_context_holds_the_keys_features_and_data_of_the_scope() {
        let root = data_tree("context", &[("oems/x/lists/x.toml", "n = 2\n")]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let manifest: Manifest = toml::from_str(
            "name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\ntable = \"fx\"\n\n[keys.\"fx.names\"]\ntype = \"list\"\ndescription = \"N\"\nsince = \"1.0.0\"\n\n[keys.\"fx.level\"]\ntype = \"int\"\ndefault = 2\ndescription = \"L\"\nsince = \"1.0.0\"\n",
        )
        .unwrap();
        let source = super::super::keys::KeySource {
            plugin: "probe".to_string(),
            from: "vendor:lunar".to_string(),
            commit: None,
            dir: "plugins/probe".to_string(),
            vendor: Some(LUNAR_VENDOR.to_string()),
        };
        let registry = Registry::of(&[(manifest, source)]).unwrap();
        let keys = CheckedKeys {
            values: vec![super::super::keys::CheckedValue {
                key: "fx.names".to_string(),
                value: super::super::keys::KeyValue::List(vec!["a".to_string()]),
                origins: vec!["profiles/p.toml:7".to_string()],
                layers: vec![super::super::keys::KeyLayer::Profile],
                plugin: "probe".to_string(),
                from: "vendor:lunar".to_string(),
            }],
            ..CheckedKeys::default()
        };
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let features = [
            feature("core/a", "lunar", &[("level", "int")]),
            feature("oems/x/b", "lunar-x", &[]),
            feature("elsewhere/c", "other", &[]),
        ];
        let input = |stage| HookInput {
            stage,
            profile: Some("p"),
            branch: "android14-6.1",
            device: Some("d"),
            keys: &keys,
            features: &features,
            sets: &[],
            groups: &[],
        };
        let plan = context_for(&env, &probe, &input(Stage::Plan)).unwrap();
        assert_eq!(plan.schema_version, 2);
        assert_eq!(plan.plugin.dir, Path::new(SANDBOX_PLUGIN_DIR));
        assert_eq!(plan.plugin.vendor.as_deref(), Some("lunar"));
        assert_eq!(plan.run.dir, Path::new(SANDBOX_RUN_DIR));
        assert_eq!(plan.build.device.as_deref(), Some("d"));
        assert_eq!(plan.keys["fx.names"].value, serde_json::json!(["a"]));
        assert_eq!(plan.keys["fx.names"].origins, ["profiles/p.toml:7"]);
        // A key no file writes has its default and no origin.
        assert_eq!(plan.keys["fx.level"].value, serde_json::json!(2));
        assert!(plan.keys["fx.level"].origins.is_empty());
        // The features of the plugin's scope only, without options at plan.
        let ids: Vec<&str> = plan.features.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["core/a", "oems/x/b"]);
        assert!(plan.features.iter().all(|f| f.options.is_none()));
        assert_eq!(plan.data.len(), 1);
        assert_eq!(plan.data[0].vendor, "lunar-x");
        let configure = context_for(&env, &probe, &input(Stage::Configure)).unwrap();
        assert_eq!(
            configure.features[0].options.as_ref().unwrap()["level"].kind,
            "int"
        );
        assert_eq!(configure.features[1].options, Some(BTreeMap::new()));
        // The context names sandbox paths only, so equal builds give equal
        // bytes, which the memo keys on.
        let text = serde_json::to_string(&plan).unwrap();
        assert!(!text.contains(&root.display().to_string()), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expectations_select_the_blocklist_feature_and_report_its_modules() {
        let Some(bwrap) = test_bwrap("expectations_select_the_blocklist_feature") else {
            return;
        };
        let root = std::env::temp_dir().join(format!("lunar-hook-expect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/vendor-v2");
        std::fs::create_dir_all(root.join("core/blocklist")).unwrap();
        std::fs::create_dir_all(root.join("blocklists")).unwrap();
        std::fs::copy(fixture.join("vendor.toml"), root.join("vendor.toml")).unwrap();
        std::fs::create_dir_all(root.join("plugins/module-blocklist")).unwrap();
        for file in ["plugin.toml", "blocklist.py"] {
            std::fs::copy(
                testing::blocklist_plugin_dir().join(file),
                root.join("plugins/module-blocklist").join(file),
            )
            .unwrap();
        }
        for file in ["manifest.toml", "config.toml", "build.toml"] {
            std::fs::copy(
                fixture.join("core/blocklist").join(file),
                root.join("core/blocklist").join(file),
            )
            .unwrap();
        }
        std::fs::write(
            root.join("blocklists/qcom-debug.toml"),
            "description = \"d\"\nmodules = [\"cam-log\"]\n",
        )
        .unwrap();
        let index = VendorIndex::from_dir(&root).unwrap();
        let mut profile = crate::config::Profile::parse(
            "name = \"p\"\nsource = \"android14-6.1\"\n[modules]\nblock = [\"rdbg\"]\nblock_lists = [\"qcom-debug\"]\n",
        )
        .unwrap();
        let dirs = [testing::blocklist_plugin_dir()];
        crate::plugin::keys::check_profile_with(&mut profile, &testing::registry(&dirs)).unwrap();
        let home = Home::new(root.join("home"));
        let mut hooks = testing::hooks(&home, &dirs, Some(bwrap));
        let mut replacing = feature("core/info", "lunar", &[]);
        replacing.replaces_modules = vec!["zram".to_string()];
        let found = expectations(
            &mut hooks,
            &index,
            &HookInput {
                stage: Stage::Plan,
                profile: Some("p"),
                branch: "android14-6.1",
                device: None,
                keys: profile.checked_keys().unwrap(),
                features: &[replacing],
                sets: &[],
                groups: &[],
            },
        )
        .unwrap();
        // The plan hook selects the blocklist feature; the configure hook
        // sees it with its options and reports the names, which are not
        // applied here.
        assert_eq!(found.select, ["core/blocklist"]);
        assert_eq!(found.not_loaded.names, ["cam_log", "rdbg", "zram"]);
        assert_eq!(
            found.not_loaded.sources["zram"],
            ["feature:core/info (plugin module-blocklist)"]
        );
        assert_eq!(
            found.not_loaded.sources["cam_log"],
            ["list:qcom-debug (plugin module-blocklist)"]
        );
        for name in ["cam_log", "rdbg", "zram"] {
            assert_eq!(
                found.not_loaded.logs[name],
                ["lunar: module {name} is blocked by the kernel blocklist"]
            );
        }
        assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_sees_no_target_or_git_directory_of_its_plugin() {
        let Some(bwrap) = test_bwrap("a_hook_sees_no_target_or_git_directory") else {
            return;
        };
        let root = hook_tree("hidden");
        bind(&root, "core/a", "hook-fixture");
        let plugin = root.join("plugins/hook-fixture");
        // The memo's content key leaves these directories out, so the hook
        // must not read them: the entry fails when it sees either.
        for dir in ["target", ".git"] {
            std::fs::create_dir_all(plugin.join(dir)).unwrap();
            std::fs::write(plugin.join(dir).join("seen"), "x").unwrap();
        }
        let run = std::fs::read_to_string(plugin.join("run.sh")).unwrap();
        std::fs::write(
            plugin.join("run.sh"),
            run.replacen(
                "here=$(dirname \"$0\")\n",
                "here=$(dirname \"$0\")\nfor d in target .git; do [ -e \"$here/$d/seen\" ] && { echo \"saw $d\" >&2; exit 3; }; done\n",
                1,
            ),
        )
        .unwrap();
        answer(
            &root,
            "plan.json",
            r#"{"schema_version": 2, "select": ["core/a"]}"#,
        );
        let planned = [feature("core/a", "lunar", &[])];
        let plan = run_fixture(&root, &bwrap, Stage::Plan, "android14-6.1", &planned);
        assert_eq!(plan.unwrap()[0].select, ["core/a"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_run_directory_and_its_parent_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!("lunar-hook-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = Home::new(root.join("home"));
        let guard = v2::RunDir::new(&home, "hook", "probe").unwrap();
        let parent = guard.parent.clone();
        assert_eq!(guard.path.parent(), Some(parent.as_path()));
        for path in [&parent, &guard.path] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }
        drop(guard);
        assert!(!parent.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fixture's entry with `check` (shell lines) run first: each
    /// line fails the hook when it finds what it looks for.
    fn checking_fixture(root: &Path, plugin: &str, check: &str) {
        let script = root.join("plugins").join(plugin).join("run.sh");
        let run = std::fs::read_to_string(&script).unwrap();
        std::fs::write(
            &script,
            run.replacen("cat > /dev/null\n", &format!("cat > /dev/null\n{check}"), 1),
        )
        .unwrap();
    }

    /// A shell line that fails the hook when `path` exists in its sandbox.
    fn unseen(path: &Path) -> String {
        format!(
            "[ -e '{0}' ] && {{ echo 'saw {0}' >&2; exit 3; }}\n",
            path.display()
        )
    }

    #[test]
    fn a_hook_whose_sandbox_would_see_a_protected_tree_does_not_start() {
        let root = hook_tree("unsafe");
        let plugin = root.join("plugins/hook-fixture");
        // LUNAR_HOME inside the plugin directory, which the sandbox binds.
        let home = plugin.join("home");
        std::fs::create_dir_all(home.join("keys/k")).unwrap();
        std::fs::write(home.join("keys/k/signing_key.pem"), "key").unwrap();
        checking_fixture(&root, "hook-fixture", &unseen(&home.join("keys")));
        answer(&root, "plan.json", r#"{"schema_version": 2}"#);
        answer(&root, "configure.json", r#"{"schema_version": 2}"#);
        // No bubblewrap is started: there is none at this path.
        let bwrap = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        let planned = [feature("core/a", "lunar", &[])];
        for stage in [Stage::Plan, Stage::Configure] {
            let result = run_fixture_in(&root, &home, &bwrap, stage, "android14-6.1", &planned);
            let (code, text, exit) = failure(result);
            assert_eq!(code, Some("plugin.sandbox_unsafe"), "{stage}: {text}");
            assert_eq!(exit, crate::infra::report::EXIT_CONFIG);
            let wanted = format!(
                "the sandbox of plugin hook-fixture would bind {}, which contains {}, the build keys of LUNAR_HOME",
                plugin.canonicalize().unwrap().display(),
                home.join("keys").canonicalize().unwrap().display()
            );
            assert!(text.contains(&wanted), "{stage}: {text}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_reads_no_canary_of_a_protected_tree() {
        let Some(bwrap) = test_bwrap("a_hook_reads_no_canary_of_a_protected_tree") else {
            return;
        };
        let root = hook_tree("canary");
        let plugin = root.join("plugins/hook-fixture");
        // LUNAR_HOME inside the plugin directory, which the sandbox binds
        // at SANDBOX_PLUGIN_DIR: without the mount policy the hook would
        // find each canary there.
        let home = plugin.join("home");
        let inside = Path::new(SANDBOX_PLUGIN_DIR).join("home");
        let protected = [
            "keys/k/signing_key.pem",
            "tmp/other-run/facts.json",
            "tmp/other-run/result.json",
            "work/b1/out/certs/signing_key.pem",
            "work/b1/src/Makefile",
            "modules/set-1/vendor_dlkm/x.ko",
            "cache/git/v.git/HEAD",
        ];
        // Bound the same way, and no protected tree: the positive controls.
        let readable = ["dist/b1/canary", "plugin-cache/p/canary"];
        let mut check = String::new();
        for canary in protected.iter().chain(&readable) {
            let path = home.join(canary);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "canary").unwrap();
        }
        for canary in readable {
            check.push_str(&format!(
                "[ \"$(cat '{0}')\" = canary ] || {{ echo 'cannot read {0}' >&2; exit 4; }}\n",
                inside.join(canary).display()
            ));
        }
        for canary in protected {
            check.push_str(&unseen(&inside.join(canary)));
            check.push_str(&unseen(&home.join(canary)));
        }
        checking_fixture(&root, "hook-fixture", &check);
        answer(&root, "plan.json", r#"{"schema_version": 2}"#);
        answer(&root, "configure.json", r#"{"schema_version": 2}"#);
        let planned = [feature("core/a", "lunar", &[])];
        // The policy keeps the sandbox from starting at all.
        for stage in [Stage::Plan, Stage::Configure] {
            let result = run_fixture_in(&root, &home, &bwrap, stage, "android14-6.1", &planned);
            let (code, text, _) = failure(result);
            assert_eq!(code, Some("plugin.sandbox_unsafe"), "{stage}: {text}");
        }
        // With LUNAR_HOME elsewhere and the protected canaries moved there,
        // the same binds start: the hook reads the positive controls at the
        // mount destination, and sees no protected canary, at either path.
        let elsewhere = root.join("home");
        for canary in protected {
            let to = elsewhere.join(canary);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::rename(home.join(canary), &to).unwrap();
            check.push_str(&unseen(&to));
        }
        for tree in ["keys", "tmp", "work", "modules", "cache"] {
            std::fs::remove_dir_all(home.join(tree)).unwrap();
        }
        checking_fixture(&root, "hook-fixture", &check);
        for stage in [Stage::Plan, Stage::Configure] {
            let result =
                run_fixture_in(&root, &elsewhere, &bwrap, stage, "android14-6.1", &planned);
            if let Err(err) = result {
                panic!("{stage}: {err:#}");
            }
        }
        // The check itself works: what the sandbox shows, it finds.
        checking_fixture(
            &root,
            "hook-fixture",
            &unseen(&Path::new(SANDBOX_PLUGIN_DIR).join("plugin.toml")),
        );
        let (code, text, _) = failure(run_fixture_in(
            &root,
            &elsewhere,
            &bwrap,
            Stage::Plan,
            "android14-6.1",
            &planned,
        ));
        assert_eq!(code, Some("plugin.hook_failed"), "{text}");
        assert!(text.contains("saw /lunar/plugin/plugin.toml"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Runs the plan hooks of the fixture copies `plugins` (below
    /// `root/plugins`, made by [`sibling`]) at the same time with
    /// LUNAR_HOME `home`, each in a run directory that holds a
    /// `facts.json`, as an embed run's does. The host holds a rendezvous:
    /// once every hook still running has written its `result.json` and
    /// `ready`, it checks that each of those run directories holds both
    /// files, then writes each one's `go`, which names the run directory
    /// of the next plugin (as lunar names it, and resolved). Returns the
    /// results and how many hooks were at the rendezvous.
    fn run_together(
        root: &Path,
        home: &Path,
        bwrap: &Bwrap,
        plugins: &[&str],
    ) -> (Vec<Result<HookResult>>, usize) {
        let home = Home::new(home);
        let runs: Vec<(v2::RunDir, PathBuf)> = plugins
            .iter()
            .map(|name| {
                let run = v2::RunDir::new(&home, "hook", name).unwrap();
                let dir = run.path.clone();
                (run, dir)
            })
            .collect();
        let facts = super::super::embed::FACTS_FILE;
        std::thread::scope(|scope| {
            let threads: Vec<_> = plugins
                .iter()
                .zip(&runs)
                .map(|(name, (run, _))| {
                    let home = &home;
                    scope.spawn(move || {
                        let plugin = vendor_plugin(root, &format!("plugins/{name}"), LUNAR_VENDOR);
                        let entry = super::super::discover::resolve_entry(&plugin, None).unwrap();
                        let bytes = format!("facts of {name}");
                        execute_in(
                            home,
                            run,
                            &plugin,
                            Stage::Plan,
                            (bwrap, &entry),
                            br#"{"stage": "plan"}"#,
                            &[(facts, bytes.as_bytes())],
                        )
                    })
                })
                .collect();
            let deadline = Instant::now() + Duration::from_secs(60);
            while threads
                .iter()
                .zip(&runs)
                .any(|(thread, (_, dir))| !thread.is_finished() && !dir.join("ready").exists())
            {
                assert!(Instant::now() < deadline, "the hooks never got ready");
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut ready = 0;
            for (index, (_, dir)) in runs.iter().enumerate() {
                if !dir.join("ready").exists() {
                    continue;
                }
                ready += 1;
                for file in [facts, lunar_plugin_api::RESULT_FILE] {
                    assert!(dir.join(file).is_file(), "{}", dir.join(file).display());
                }
                let next = &runs[(index + 1) % runs.len()].1;
                let named = format!(
                    "{}\n{}\n",
                    next.display(),
                    next.canonicalize().unwrap().display()
                );
                std::fs::write(dir.join("go.new"), named).unwrap();
                std::fs::rename(dir.join("go.new"), dir.join("go")).unwrap();
            }
            let results = threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect();
            (results, ready)
        })
    }

    /// A copy `name` of the fixture plugin below `root/plugins` that, at
    /// the rendezvous of [`run_together`], reads its own `facts.json` and
    /// `result.json` at the mount destination and neither of the other
    /// run directory, then runs `check` and answers `plan`.
    fn sibling(root: &Path, name: &str, check: &str) {
        let dir = root.join("plugins").join(name);
        copy_dir(&root.join("plugins/hook-fixture"), &dir);
        let manifest = std::fs::read_to_string(dir.join("plugin.toml")).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            manifest.replace("name = \"hook-fixture\"", &format!("name = \"{name}\"")),
        )
        .unwrap();
        let out = "$LUNAR_PLUGIN_OUT";
        let rendezvous = format!(
            "cp \"$here/answers/plan.json\" \"{out}/result.json\"\n\
             [ \"$(cat {SANDBOX_RUN_DIR}/facts.json)\" = 'facts of {name}' ] || {{ echo 'cannot read its facts.json' >&2; exit 4; }}\n\
             [ -s {SANDBOX_RUN_DIR}/result.json ] || {{ echo 'cannot read its result.json' >&2; exit 4; }}\n\
             : > \"{out}/ready\"\n\
             i=0\n\
             while [ ! -e \"{out}/go\" ]; do i=$((i + 1)); [ $i -gt 1200 ] && {{ echo 'no go' >&2; exit 5; }}; sleep 0.05; done\n\
             while read -r other; do for f in facts.json result.json; do\n\
             [ -e \"$other/$f\" ] && {{ echo \"saw $other/$f\" >&2; exit 3; }}\n\
             cat \"$other/$f\" 2>/dev/null && {{ echo \"read $other/$f\" >&2; exit 3; }}\n\
             done; done < \"{out}/go\"\n\
             {check}"
        );
        checking_fixture(root, name, &rendezvous);
        std::fs::write(dir.join("answers/plan.json"), r#"{"schema_version": 2}"#).unwrap();
    }

    #[test]
    fn hooks_that_run_together_never_see_each_others_run_directories() {
        let Some(bwrap) =
            test_bwrap("hooks_that_run_together_never_see_each_others_run_directories")
        else {
            return;
        };
        let root = hook_tree("together");
        // The scratch directory resolves apart from the rest of LUNAR_HOME.
        let home = root.join("home");
        let scratch = root.join("exposer/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&scratch, home.join("tmp")).unwrap();
        let mut check = String::new();
        for path in [home.join("tmp"), scratch.clone(), root.join("exposer")] {
            check.push_str(&unseen(&path));
        }
        check.push_str("for f in /lunar/plugin/scratch/*/run/facts.json /lunar/plugin/scratch/*/run/result.json; do [ -e \"$f\" ] && { echo \"saw $f\" >&2; exit 3; }; done\n");
        for name in ["hook-a", "hook-b"] {
            sibling(&root, name, &check);
        }
        let (results, ready) = run_together(&root, &home, &bwrap, &["hook-a", "hook-b"]);
        for result in results {
            if let Err(err) = result {
                panic!("{err:#}");
            }
        }
        assert_eq!(ready, 2);
        // A plugin directory that holds the scratch directory (and no key)
        // would show every run's directory: that run does not start, and
        // the one beside it runs as before.
        copy_dir(&root.join("plugins/hook-a"), &root.join("exposer"));
        let manifest = std::fs::read_to_string(root.join("exposer/plugin.toml")).unwrap();
        std::fs::write(
            root.join("exposer/plugin.toml"),
            manifest.replace("name = \"hook-a\"", "name = \"exposer\""),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("plugins")).unwrap();
        std::os::unix::fs::symlink(root.join("exposer"), root.join("plugins/exposer")).unwrap();
        let (results, ready) = run_together(&root, &home, &bwrap, &["exposer", "hook-a"]);
        assert_eq!(ready, 1);
        let mut results = results.into_iter();
        let (code, text, _) = failure(results.next().unwrap().map(|_| Vec::new()));
        assert_eq!(code, Some("plugin.sandbox_unsafe"), "{text}");
        assert!(
            text.contains(&format!(
                "which contains {}, the scratch directory",
                scratch.canonicalize().unwrap().display()
            )),
            "{text}"
        );
        if let Err(err) = results.next().unwrap() {
            panic!("{err:#}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hooks_answer_in_the_sandbox_and_equal_runs_are_remembered() {
        let Some(bwrap) = test_bwrap("hooks_answer_in_the_sandbox") else {
            return;
        };
        let root = hook_tree("answers");
        bind(&root, "core/a", "hook-fixture");
        answer(
            &root,
            "plan.json",
            r#"{"schema_version": 2, "select": ["core/a", "core/a"], "warnings": ["a warning"]}"#,
        );
        answer(
            &root,
            "configure.json",
            r#"{"schema_version": 2, "options": {"core/a": {"level": 3, "name": "x", "on": true, "t": "m", "addr": "0x1f"}},
                "expect": {"modules_not_loaded": [{"name": "rdbg-x", "origin": "profile"}],
                           "not_loaded_log": "lunar: module {name} is not loaded"},
                "record": {"lists": ["a"]}}"#,
        );
        let planned = [feature("core/a", "lunar", &[])];
        let plan = run_fixture(&root, &bwrap, Stage::Plan, "android14-6.1", &planned).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].plugin, "hook-fixture");
        assert_eq!(plan[0].from, "vendor:lunar");
        assert_eq!(plan[0].vendor.as_deref(), Some("lunar"));
        assert_eq!(plan[0].select, ["core/a"]);
        assert_eq!(plan[0].warnings, ["a warning"]);
        let configured = [feature(
            "core/a",
            "lunar",
            &[
                ("level", "int"),
                ("name", "string"),
                ("on", "bool"),
                ("t", "tristate"),
                ("addr", "hex"),
            ],
        )];
        let configure = run_fixture(
            &root,
            &bwrap,
            Stage::Configure,
            "android14-6.1",
            &configured,
        )
        .unwrap();
        assert_eq!(configure[0].options["core/a"]["level"], 3);
        let expect = configure[0].expect.as_ref().unwrap();
        assert_eq!(expect.modules_not_loaded[0].name, "rdbg-x");
        assert_eq!(
            configure[0].record,
            Some(serde_json::json!({"lists": ["a"]}))
        );
        // The run directory is gone.
        let left: Vec<_> = std::fs::read_dir(root.join("home/tmp")).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        // The same plugin with the same context answers from the memo: no
        // bubblewrap is started.
        let gone = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        let again = run_fixture(&root, &gone, Stage::Plan, "android14-6.1", &planned).unwrap();
        assert_eq!(again, plan);
        // A changed plugin directory runs again.
        answer(&root, "mode", "crash\n");
        assert!(run_fixture(&root, &gone, Stage::Plan, "android14-6.1", &planned).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn errors_of_a_hook_reject_the_build() {
        let Some(bwrap) = test_bwrap("errors_of_a_hook_reject_the_build") else {
            return;
        };
        let root = hook_tree("rejected");
        answer(
            &root,
            "plan.json",
            r#"{"schema_version": 2, "errors": ["block list x is missing", "and y"]}"#,
        );
        let (code, text, exit) = failure(run_fixture(
            &root,
            &bwrap,
            Stage::Plan,
            "android14-6.1",
            &[],
        ));
        assert_eq!(code, Some("plugin.hook_rejected"));
        assert_eq!(exit, crate::infra::report::EXIT_CONFIG);
        assert!(
            text.contains("plugin hook-fixture (vendor:lunar): block list x is missing"),
            "{text}"
        );
        assert!(
            text.contains("plugin hook-fixture (vendor:lunar): and y"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_selects_existing_features_downwards_and_never_an_unsafe_one() {
        let Some(bwrap) = test_bwrap("a_hook_selects_downwards") else {
            return;
        };
        let root = hook_tree("select");
        bind(&root, "core/a", "hook-fixture");
        for (select, wanted) in [
            ("oems/x/b", "which vendor lunar does not require"),
            (
                "core/u",
                "E-UNSAFE-DIRECT it selects core/u, which only the unsafe key [unsafe] force = true selects",
            ),
            (
                "core/nope",
                "which is not a feature ID of the vendor source",
            ),
        ] {
            answer(
                &root,
                "plan.json",
                &format!(r#"{{"schema_version": 2, "select": ["{select}"]}}"#),
            );
            let (code, text, exit) = failure(run_fixture(
                &root,
                &bwrap,
                Stage::Plan,
                "android14-6.1",
                &[],
            ));
            assert_eq!(code, Some("plugin.hook_failed"), "{select}: {text}");
            assert_eq!(exit, crate::infra::report::EXIT_FAILURE);
            assert!(text.contains(wanted), "{select}: {text}");
        }
        // A feature of a vendor that does not serve the branch.
        answer(
            &root,
            "plan.json",
            r#"{"schema_version": 2, "select": ["core/a"]}"#,
        );
        let (code, text, _) = failure(run_fixture(
            &root,
            &bwrap,
            Stage::Plan,
            "android15-6.6",
            &[],
        ));
        assert_eq!(code, Some("vendor.branch_unsupported"), "{text}");
        assert!(
            text.contains("which does not serve branch android15-6.6"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_sets_declared_options_of_planned_features_of_its_scope() {
        let Some(bwrap) = test_bwrap("a_hook_sets_declared_options") else {
            return;
        };
        let root = hook_tree("options");
        bind(&root, "core/a", "hook-fixture");
        let planned = [
            feature("core/a", "lunar", &[("level", "int"), ("addr", "hex")]),
            feature("elsewhere/c", "other", &[("level", "int")]),
        ];
        for (options, wanted) in [
            (
                r#"{"core/z": {"level": 1}}"#,
                "sets options of core/z, which is not a planned feature of its scope",
            ),
            (
                r#"{"elsewhere/c": {"level": 1}}"#,
                "sets options of elsewhere/c, which is not a planned feature of its scope",
            ),
            (
                r#"{"core/a": {"depth": 1}}"#,
                "sets option depth of core/a, which the feature does not declare",
            ),
            (r#"{"core/a": {"level": "1"}}"#, "does not fit its type int"),
            (r#"{"core/a": {"addr": "1f"}}"#, "does not fit its type hex"),
        ] {
            answer(
                &root,
                "configure.json",
                &format!(r#"{{"schema_version": 2, "options": {options}}}"#),
            );
            let (code, text, _) = failure(run_fixture(
                &root,
                &bwrap,
                Stage::Configure,
                "android14-6.1",
                &planned,
            ));
            assert_eq!(code, Some("plugin.hook_failed"), "{options}: {text}");
            assert!(text.contains(wanted), "{options}: {text}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_string_option_has_no_make_or_quote_characters() {
        let Some(bwrap) = test_bwrap("a_hook_string_option_has_no_make_or_quote_characters") else {
            return;
        };
        let root = hook_tree("string-options");
        bind(&root, "core/a", "hook-fixture");
        let planned = [feature(
            "core/a",
            "lunar",
            &[("name", "string"), ("pick", "enum")],
        )];
        let configure = |options: &str| {
            answer(
                &root,
                "configure.json",
                &format!(r#"{{"schema_version": 2, "options": {options}}}"#),
            );
            run_fixture(&root, &bwrap, Stage::Configure, "android14-6.1", &planned)
        };
        for options in [
            r#"{"core/a": {"name": "a$(shell id)"}}"#,
            r#"{"core/a": {"name": "a # b"}}"#,
            r#"{"core/a": {"name": "a\" b"}}"#,
            r#"{"core/a": {"name": "a\\"}}"#,
            r#"{"core/a": {"name": "a\tb"}}"#,
            r#"{"core/a": {"pick": "x$y"}}"#,
        ] {
            let (code, text, _) = failure(configure(options));
            assert_eq!(code, Some("plugin.hook_failed"), "{options}: {text}");
            assert!(
                text.contains("which has a control character, $, #, \" or \\"),
                "{options}: {text}"
            );
        }
        let ok = configure(r#"{"core/a": {"name": "rdbg,cam_log", "pick": "lz4-1.0"}}"#).unwrap();
        assert_eq!(ok[0].options["core/a"]["name"], "rdbg,cam_log");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_answers_its_own_stage_within_the_limits() {
        let Some(bwrap) = test_bwrap("a_hook_answers_its_own_stage") else {
            return;
        };
        let root = hook_tree("limits");
        let big = "x".repeat(RECORD_LIMIT);
        let huge = "x".repeat(RESULT_LIMIT as usize);
        for (stage, text, wanted) in [
            (Stage::Plan, r#"{"schema_version": 2, "options": {}}"#.to_string(), "it answered options, which only the configure hook answers"),
            (Stage::Plan, r#"{"schema_version": 2, "record": {}}"#.to_string(), "it answered record, which only the configure and embed hooks answer"),
            (Stage::Configure, r#"{"schema_version": 2, "select": []}"#.to_string(), "it answered select, which only the plan hook answers"),
            (Stage::Plan, r#"{"schema_version": 2, "embed": []}"#.to_string(), "it answered embed, which only the embed hook answers"),
            (Stage::Configure, r#"{"schema_version": 2, "embed": [{"feature": "core/a"}]}"#.to_string(), "it answered embed, which only the embed hook answers"),
            (Stage::Plan, r#"{"schema_version": 1}"#.to_string(), "schema_version 1, not 2"),
            (Stage::Plan, r#"{"schema_version": 2, "extra": 1}"#.to_string(), "not a protocol v2 result"),
            (Stage::Plan, "{".to_string(), "not a protocol v2 result"),
            (Stage::Plan, r#"{"schema_version": 2, "warnings": ["a\u001bb"]}"#.to_string(), "has control characters"),
            (Stage::Plan, format!(r#"{{"schema_version": 2, "warnings": ["{}"]}}"#, "w".repeat(TEXT_LIMIT + 1)), "longer than 4096 bytes"),
            (Stage::Configure, format!(r#"{{"schema_version": 2, "record": {{"r": "{big}"}}}}"#), "more than 65536"),
            (Stage::Configure, format!(r#"{{"schema_version": 2, "record": "{huge}"}}"#), "larger than 1048576 bytes"),
            (Stage::Configure, r#"{"schema_version": 2, "expect": {"modules_not_loaded": [{"name": "a b", "origin": "p"}]}}"#.to_string(), "must be a module name"),
            (Stage::Configure, r#"{"schema_version": 2, "expect": {"not_loaded_log": "{name} {name}"}}"#.to_string(), "exactly one {name}"),
        ] {
            answer(&root, &format!("{stage}.json"), &text);
            let (code, message, exit) =
                failure(run_fixture(&root, &bwrap, stage, "android14-6.1", &[]));
            assert_eq!(code, Some("plugin.hook_failed"), "{wanted}: {message}");
            assert_eq!(exit, crate::infra::report::EXIT_FAILURE);
            assert!(message.contains(wanted), "{wanted}: {message}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_that_crashes_hangs_or_writes_nothing_fails() {
        let Some(bwrap) = test_bwrap("a_hook_that_crashes_hangs_or_writes_nothing_fails") else {
            return;
        };
        let root = hook_tree("failures");
        let manifest = root.join("plugins/hook-fixture/plugin.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            text.replace(
                "version = \"1.0.0\"\n",
                "version = \"1.0.0\"\ntimeout = 1\n",
            ),
        )
        .unwrap();
        for (mode, wanted) in [
            (
                "crash",
                "its entry exited with exit status: 1\nstderr:\nhook-fixture: crashing at plan",
            ),
            ("no-result", "its entry wrote no result.json"),
            ("sleep", "it did not finish within its timeout of 1 s"),
        ] {
            answer(&root, "mode", mode);
            let started = Instant::now();
            let (code, text, exit) = failure(run_fixture(
                &root,
                &bwrap,
                Stage::Plan,
                "android14-6.1",
                &[],
            ));
            assert_eq!(code, Some("plugin.hook_failed"), "{mode}: {text}");
            assert_eq!(exit, crate::infra::report::EXIT_FAILURE);
            assert!(text.contains(wanted), "{mode}: {text}");
            assert!(started.elapsed() < Duration::from_secs(20), "{mode}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hook_plugin_that_cannot_run_is_an_error() {
        let root = hook_tree("unrunnable");
        let index = VendorIndex::from_dir(&root).unwrap();
        let registry = Registry::default();
        let home = Home::new(root.join("home"));
        let bwrap = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: Some(bwrap),
        };
        let keys = CheckedKeys::default();
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &[],
            sets: &[],
            groups: &[],
        };
        // Not locked as declared.
        let plugins = HookPlugins::of(vec![HookPlugin {
            plugin: vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR),
            problem: Some("lunar.lock does not lock it".to_string()),
        }]);
        let err = run_stage(&env, &plugins, &input).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.not_locked")
        );
        // A Rust plugin whose dependencies are not fetched.
        let dir = root.join("plugins/hook-fixture");
        let text = std::fs::read_to_string(dir.join("plugin.toml")).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            text.replace("exec = [\"run.sh\"]", "cargo = \"hook-fixture\""),
        )
        .unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"hook-fixture\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        let plugins = HookPlugins::of(vec![HookPlugin {
            plugin: vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR),
            problem: None,
        }]);
        let err = run_stage(&env, &plugins, &input).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.not_fetched"),
            "{err:#}"
        );
        // A stage the plugin does not hook runs nothing.
        let none = run_stage(
            &env,
            &HookPlugins::default(),
            &HookInput {
                stage: Stage::Configure,
                ..input
            },
        )
        .unwrap();
        assert!(none.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_plugins_load_only_from_the_indexed_commit() {
        // The fixture's lunar.lock locks another vendor commit than the
        // one indexed here: as if it was locked again in between.
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = hook_tree("lock-changed");
        let commit = commit_all(&root);
        let index = VendorIndex::from_commit(&std::env::temp_dir(), &root, &commit).unwrap();
        let home = Home::new(root.join("home"));
        let err = match HookPlugins::load(&project, &home, &index) {
            Ok(_) => panic!("loaded from a lock that changed"),
            Err(err) => err,
        };
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("vendor.lock_mismatch"),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("the lock changed while it ran"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_profile_without_features_loads_plugins_only_for_requires() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = hook_tree("may-require");
        let tmp = std::env::temp_dir();
        let commit = commit_all(&root);
        let index = VendorIndex::from_commit(&tmp, &root, &commit).unwrap();
        assert!(!may_require(&project, &index));
        // A working tree is read by the full load, with its checks.
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(may_require(&project, &index));
        let file = root.join("plugins/hook-fixture/plugin.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{text}\n[[requires]]\nplugin = \"other\"\n")).unwrap();
        let commit = commit_all(&root);
        let index = VendorIndex::from_commit(&tmp, &root, &commit).unwrap();
        assert!(may_require(&project, &index));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_hook_plugins_of_a_working_tree_are_read_in_place() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = hook_tree("load");
        let index = VendorIndex::from_dir(&root).unwrap();
        let home = Home::new(root.join("home"));
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        assert!(found.broken.is_empty());
        let names: Vec<&str> = found
            .plugins
            .iter()
            .map(|p| p.plugin.name.as_str())
            .collect();
        assert_eq!(names, ["hook-fixture"]);
        let plugin = &found.plugins[0];
        assert!(plugin.problem.is_none());
        assert_eq!(plugin.plugin.dir, root.join("plugins/hook-fixture"));
        assert!(matches!(
            &plugin.plugin.origin,
            Origin::Vendor { owner, path, .. } if owner == "lunar" && path == "plugins/hook-fixture"
        ));
        assert_eq!(found.of_stage(Stage::Configure).count(), 1);
        // A declared plugin without hooks is not one.
        let file = root.join("plugins/hook-fixture/plugin.toml");
        let mut table: toml::Table = std::fs::read_to_string(&file).unwrap().parse().unwrap();
        table.remove("hooks").unwrap();
        std::fs::write(&file, toml::to_string(&table).unwrap()).unwrap();
        // Indexed anew: lunar checks the plugin.toml it indexed.
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(
            HookPlugins::load(&project, &home, &index)
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_embed_hook_answers_only_its_own_fields() {
        let root = hook_tree("embed-fields");
        let plugin = vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR);
        let ok: HookResult = serde_json::from_str(
            r#"{"schema_version": 2, "embed": [], "record": {}, "warnings": ["w"]}"#,
        )
        .unwrap();
        assert!(check_frame(&plugin, Stage::Embed, &ok).is_ok());
        for (text, wanted) in [
            (
                r#"{"schema_version": 2, "select": []}"#,
                "it answered select, which only the plan hook answers",
            ),
            (
                r#"{"schema_version": 2, "options": {}}"#,
                "it answered options, which only the configure hook answers",
            ),
            (
                r#"{"schema_version": 2, "expect": {}}"#,
                "it answered expect, which only the configure hook answers",
            ),
        ] {
            let result: HookResult = serde_json::from_str(text).unwrap();
            let (code, message, exit) =
                failure(check_frame(&plugin, Stage::Embed, &result).map(|()| Vec::new()));
            assert_eq!(code, Some("plugin.hook_failed"), "{wanted}: {message}");
            assert_eq!(exit, crate::infra::report::EXIT_FAILURE);
            assert!(message.contains("the embed hook failed"), "{message}");
            assert!(message.contains(wanted), "{wanted}: {message}");
        }
        // Feature resolution never runs the embed stage.
        let index = VendorIndex::from_dir(&root).unwrap();
        let registry = Registry::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let keys = CheckedKeys::default();
        let input = HookInput {
            stage: Stage::Embed,
            profile: None,
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &[],
            sets: &[],
            groups: &[],
        };
        assert!(run_stage(&env, &HookPlugins::default(), &input).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plan_context_has_the_sets_and_groups_and_no_embed_fields() {
        let root = hook_tree("plan-groups");
        let index = VendorIndex::from_dir(&root).unwrap();
        let registry = Registry::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let plugin = vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR);
        let keys = CheckedKeys::default();
        let sets = ["aurora-1".to_string(), "aurora-2".to_string()];
        let groups = [HookGroup {
            id: "groups/demo/wifi".to_string(),
            vendor: "qcom".to_string(),
            ..HookGroup::default()
        }];
        let mut with_embed = feature("core/a", "lunar", &[]);
        with_embed.generated = Some(vec!["x.h".to_string()]);
        let features = [with_embed];
        for stage in [Stage::Plan, Stage::Configure] {
            let input = HookInput {
                stage,
                profile: None,
                branch: "android14-6.1",
                device: Some("aurora"),
                keys: &keys,
                features: &features,
                sets: &sets,
                groups: &groups,
            };
            let context = context_for(&env, &plugin, &input).unwrap();
            assert_eq!(context.build.sets, sets);
            assert_eq!(context.features[0].generated, None);
            assert_eq!(context.round, None);
            let text = serde_json::to_string(&context).unwrap();
            match stage {
                Stage::Plan => assert!(
                    text.contains(r#""groups":[{"id":"groups/demo/wifi","vendor":"qcom"}]"#),
                    "{text}"
                ),
                _ => assert!(!text.contains("groups"), "{text}"),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vendor_may_declare_several_embed_plugins() {
        let embed = |name: &str| {
            format!(
                "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"plan\", \"embed\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
            )
        };
        // The index keeps every declared plugin with its hooks.
        let root = data_tree(
            "embed-one",
            &[
                ("plugins/probe/plugin.toml", &embed("probe")),
                ("oems/x/plugins/xprobe/plugin.toml", &embed("xprobe")),
            ],
        );
        let tmp = std::env::temp_dir();
        let commit = commit_all(&root);
        for index in [
            VendorIndex::from_dir(&root).unwrap(),
            VendorIndex::from_commit(&tmp, &root, &commit).unwrap(),
        ] {
            let found: Vec<(&str, &str, &str, bool)> = index
                .plugins
                .iter()
                .map(|p| {
                    (
                        p.vendor.as_str(),
                        p.name.as_str(),
                        p.path.as_str(),
                        p.hooks("embed"),
                    )
                })
                .collect();
            assert_eq!(
                found,
                [
                    ("lunar", "probe", "plugins/probe", true),
                    ("lunar-x", "xprobe", "oems/x/plugins/xprobe", true)
                ]
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        // Two in the root vendor: each feature names the one that writes it.
        let vendor_toml = "schema = 1\nid = \"lunar\"\nname = \"lunar\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nmembers = [\"oems/x\"]\nplugins = [\"plugins/probe\", \"plugins/second\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
        let root = data_tree(
            "embed-two",
            &[
                ("vendor.toml", vendor_toml),
                ("plugins/probe/plugin.toml", &embed("probe")),
                ("plugins/second/plugin.toml", &embed("second")),
            ],
        );
        let commit = commit_all(&root);
        for index in [
            VendorIndex::from_dir(&root).unwrap(),
            VendorIndex::from_commit(&tmp, &root, &commit).unwrap(),
        ] {
            let names: Vec<&str> = index
                .plugins
                .iter()
                .filter(|p| p.hooks("embed"))
                .map(|p| p.name.as_str())
                .collect();
            assert_eq!(names, ["probe", "second"]);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plan_hook_gets_the_module_groups_of_its_scope_across_repositories() {
        let base =
            std::env::temp_dir().join(format!("lunar-hook-group-repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let write = |path: std::path::PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"public\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
            )
        };
        let plan = |name: &str| {
            format!(
                "name = \"{name}\"\nschema = 1\nversion = \"1\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n"
            )
        };
        let (lunar, acme) = (base.join("lunar"), base.join("acme"));
        write(
            lunar.join("vendor.toml"),
            &vendor_toml("lunar", "", "plugins = [\"plugins/probe\"]\n"),
        );
        write(lunar.join("plugins/probe/plugin.toml"), &plan("probe"));
        // acme requires lunar; its member requires acme alone.
        write(
            acme.join("vendor.toml"),
            &vendor_toml(
                "acme",
                "acme",
                "members = [\"acme/oem\"]\nrequires = [\"lunar\"]\n",
            ),
        );
        write(
            acme.join("acme/oem/vendor.toml"),
            &vendor_toml(
                "acme-oem",
                "acme/oem",
                "requires = [\"acme\"]\nplugins = [\"acme/oem/plugins/oprobe\"]\n",
            ),
        );
        write(
            acme.join("acme/oem/plugins/oprobe/plugin.toml"),
            &plan("oprobe"),
        );
        let index = VendorIndex::compose(vec![
            VendorIndex::part_from_dir(&lunar).unwrap(),
            VendorIndex::part_from_dir(&acme).unwrap(),
        ])
        .unwrap()
        .unwrap();
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(base.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let group = |id: &str, vendor: &str| HookGroup {
            id: id.to_string(),
            vendor: vendor.to_string(),
            ..HookGroup::default()
        };
        let groups = [
            group("groups/root", "lunar"),
            group("acme/grp", "acme"),
            group("acme/oem/grp", "acme-oem"),
            group("groups/demo/wifi", "qcom"),
        ];
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &[],
            sets: &[],
            groups: &groups,
        };
        let seen = |plugin: &Plugin| -> Vec<String> {
            context_for(&env, plugin, &input)
                .unwrap()
                .groups
                .unwrap()
                .into_iter()
                .map(|g| g.id)
                .collect()
        };
        // lunar's plugin sees acme, which requires lunar, but not acme's
        // member; it keeps lunar's groups and the source repository's.
        let mut probe = vendor_plugin(&lunar, "plugins/probe", LUNAR_VENDOR);
        assert_eq!(
            seen(&probe),
            ["groups/root", "acme/grp", "groups/demo/wifi"]
        );
        // The member's plugin keeps the groups of its own repository and
        // the source repository's, never lunar's, which it does not see.
        let mut oprobe = vendor_plugin(&acme, "acme/oem/plugins/oprobe", "acme-oem");
        if let Origin::Vendor { id, .. } = &mut oprobe.origin {
            *id = "acme".to_string();
        }
        assert_eq!(
            seen(&oprobe),
            ["acme/grp", "acme/oem/grp", "groups/demo/wifi"]
        );
        // The project's plugins see every group.
        probe.origin = Origin::Project;
        assert_eq!(seen(&probe).len(), 4);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_shadowed_embed_plugin_is_matched_in_its_own_repository() {
        let base =
            std::env::temp_dir().join(format!("lunar-hook-embed-repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let write = |path: std::path::PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"public\"\nbranches = [\"*\"]\n{extra}license = {{ spdx = \"GPL-2.0-only\" }}\n"
            )
        };
        let embed = "name = \"p\"\nschema = 1\nversion = \"1\"\nhooks = [\"embed\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
        let (lunar, acme) = (base.join("lunar"), base.join("acme"));
        write(lunar.join("vendor.toml"), &vendor_toml("lunar", "", ""));
        write(lunar.join("sched/x/manifest.toml"), "");
        // lunar's repository has plugins/p too, which no vendor declares.
        write(lunar.join("plugins/p/plugin.toml"), embed);
        write(
            acme.join("vendor.toml"),
            &vendor_toml(
                "acme",
                "acme",
                "requires = [\"lunar\"]\nplugins = [\"plugins/p\"]\n",
            ),
        );
        write(acme.join("plugins/p/plugin.toml"), embed);
        write(acme.join("acme/drv/x/manifest.toml"), "plugin = \"p\"\n");
        let index = VendorIndex::compose(vec![
            VendorIndex::part_from_dir(&lunar).unwrap(),
            VendorIndex::part_from_dir(&acme).unwrap(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            index.bound_plugin("acme/drv/x").map(|p| p.vendor.as_str()),
            Some("acme")
        );
        let shadowed = |from: &str| {
            let mut found = HookPlugins::of(Vec::new());
            found.shadowed.push(super::super::vendor::Shadowed {
                name: "p".to_string(),
                from: from.to_string(),
                path: "plugins/p".to_string(),
                by: base.join("own/p"),
            });
            found
        };
        // Shadowed in lunar's repository: not acme's plugin at that path.
        assert!(matches!(
            shadowed("vendor:lunar").embed_plugin(&index, "acme/drv/x"),
            EmbedPluginOf::None
        ));
        assert!(matches!(
            shadowed("vendor:acme").embed_plugin(&index, "acme/drv/x"),
            EmbedPluginOf::Shadowed(s) if s.from == "vendor:acme"
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_project_plugin_of_the_same_name_shadows_the_embed_plugin() {
        let mut project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = hook_tree("embed-shadow");
        let file = root.join("plugins/hook-fixture/plugin.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            text.replace("  \"configure\",\n", "  \"configure\",\n  \"embed\",\n"),
        )
        .unwrap();
        bind(&root, "core/a", "hook-fixture");
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        assert_eq!(index.plugin_of("core/a"), Some("hook-fixture"));
        let home = Home::new(root.join("home"));
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        assert!(matches!(
            found.embed_plugin(&index, "core/a"),
            EmbedPluginOf::Found(p) if p.plugin.name == "hook-fixture"
        ));
        // A feature that names no plugin has no embed plugin.
        assert!(matches!(
            found.embed_plugin(&index, "oems/x/core/b"),
            EmbedPluginOf::None
        ));
        // A project plugin of that name without hooks cannot drive the
        // feature that names it, so it is refused.
        let own = root.join("own");
        std::fs::create_dir_all(own.join("hook-fixture")).unwrap();
        std::fs::write(
            own.join("hook-fixture/plugin.toml"),
            "name = \"hook-fixture\"\nschema = 1\nversion = \"1.0.0\"\n\n[entry]\nexec = [\"run.sh\"]\n",
        )
        .unwrap();
        project.config.plugins.paths = vec![own.display().to_string()];
        let err = format!(
            "{:#}",
            HookPlugins::load(&project, &home, &index).unwrap_err()
        );
        assert!(
            err.contains(
                "overrides the plugin hook-fixture that core/a names, and it cannot drive core/a"
            ),
            "{err}"
        );
        // One with a plan hook drives it, and shadows the embed plugin.
        std::fs::write(
            own.join("hook-fixture/plugin.toml"),
            "name = \"hook-fixture\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"plan\"]\npermission = \"sandbox\"\n\n[entry]\nexec = [\"run.sh\"]\n",
        )
        .unwrap();
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        assert!(
            found
                .plugins
                .iter()
                .all(|p| matches!(p.plugin.origin, Origin::Project)),
            "{:?}",
            found.plugins
        );
        match found.embed_plugin(&index, "core/a") {
            EmbedPluginOf::Shadowed(shadowed) => {
                assert_eq!(shadowed.path, "plugins/hook-fixture");
                assert_eq!(shadowed.by, own.join("hook-fixture"));
            }
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_embed_hook_whose_sandbox_would_see_a_protected_tree_does_not_start() {
        let root = hook_tree("unsafe-embed");
        let plugin = root.join("plugins/hook-fixture");
        let file = plugin.join("plugin.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            text.replace("  \"configure\",\n", "  \"configure\",\n  \"embed\",\n"),
        )
        .unwrap();
        bind(&root, "core/a", "hook-fixture");
        // LUNAR_HOME inside the plugin directory, which the sandbox binds.
        let home = plugin.join("home");
        std::fs::create_dir_all(home.join("keys/k")).unwrap();
        std::fs::write(home.join("keys/k/signing_key.pem"), "key").unwrap();
        let index = VendorIndex::from_dir(&root).unwrap();
        let registry = Registry::default();
        let home = Home::new(home);
        // No bubblewrap is started: there is none at this path.
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: Some(Bwrap {
                program: "/nonexistent/bwrap".into(),
                disable_userns: true,
            }),
        };
        let plugins = HookPlugins::of(vec![HookPlugin {
            plugin: vendor_plugin(&root, "plugins/hook-fixture", LUNAR_VENDOR),
            problem: None,
        }]);
        let keys = CheckedKeys::default();
        let targets = [super::super::embed::EmbedTarget {
            id: "core/a".to_string(),
            vendor: LUNAR_VENDOR.to_string(),
            plugin: "hook-fixture".to_string(),
            mode: crate::config::FeatureMode::Builtin,
            generated: vec!["a.h".to_string()],
            files: vec!["a.h".to_string()],
            blob_dir: None,
            incbin: BTreeMap::new(),
            inventory: Vec::new(),
        }];
        let consumer = super::super::embed::Consumer::default();
        let input = super::super::embed::EmbedInput {
            round: 1,
            build: lunar_plugin_api::HookBuild::default(),
            keys: &keys,
            targets: &targets,
            consumer: &consumer,
            src: &root.join("src"),
            logs: &root.join("logs"),
        };
        let mut owned = super::super::embed::Owned::default();
        let result = super::super::embed::run_round(&env, &plugins, &input, &mut owned);
        let (code, text, exit) = failure(result.map(|_| Vec::new()));
        assert_eq!(code, Some("plugin.sandbox_unsafe"), "{text}");
        assert_eq!(exit, crate::infra::report::EXIT_CONFIG);
        let wanted = format!(
            "the sandbox of plugin hook-fixture would bind {}, which contains {}, the build keys of LUNAR_HOME",
            plugin.canonicalize().unwrap().display(),
            home.root().join("keys").canonicalize().unwrap().display()
        );
        assert!(text.contains(&wanted), "{text}");
        assert!(!root.join("logs").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_working_tree_plugin_in_the_scratch_directory_gets_no_scratch_binding() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        // A vendor working tree that lies in LUNAR_HOME's scratch
        // directory: lunar reads its plugins in place and made none of it.
        let base = std::env::temp_dir().join(format!("lunar-hook-in-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        std::fs::create_dir_all(home.join("tmp")).unwrap();
        let root = home.join("tmp/vendor");
        std::fs::rename(hook_tree("in-place"), &root).unwrap();
        answer(&root, "plan.json", r#"{"schema_version": 2}"#);
        let index = VendorIndex::from_dir(&root).unwrap();
        let home = Home::new(home);
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        let in_place = &found.plugins[0].plugin;
        assert_eq!(in_place.dir, root.join("plugins/hook-fixture"));
        assert_eq!(in_place.extracted, None);
        let registry = Registry::default();
        // No bubblewrap is started: there is none at this path.
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: Some(Bwrap {
                program: "/nonexistent/bwrap".into(),
                disable_userns: true,
            }),
        };
        let keys = CheckedKeys::default();
        let planned = [feature("core/a", "lunar", &[])];
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &planned,
            sets: &[],
            groups: &[],
        };
        let (code, text, exit) = failure(run_stage(&env, &found, &input));
        assert_eq!(code, Some("plugin.sandbox_unsafe"), "{text}");
        assert_eq!(exit, crate::infra::report::EXIT_CONFIG);
        let tmp = home.root().join("tmp").canonicalize().unwrap();
        let wanted = format!(
            "the sandbox of plugin hook-fixture would bind {}, which lies inside {}, the scratch directory",
            tmp.join("vendor/plugins/hook-fixture").display(),
            tmp.display()
        );
        assert!(text.contains(&wanted), "{text}");
        // The same directory as one that lunar extracted passes the check:
        // only starting the missing bubblewrap fails.
        let extracted = HookPlugins::of(vec![HookPlugin {
            plugin: Plugin {
                extracted: Some(root.clone()),
                ..in_place.clone()
            },
            problem: None,
        }]);
        let err = format!("{:#}", run_stage(&env, &extracted, &input).unwrap_err());
        assert!(err.contains("cannot start /nonexistent/bwrap"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_working_tree_declares_each_plugin_name_in_one_directory() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let plugin = "name = \"probe\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"plan\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
        let member = "schema = 1\nid = \"lunar-x\"\nname = \"lunar-x\"\nnamespace = \"oems/x\"\nvisibility = \"private\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nplugins = [\"oems/x/plugins/probe\"]\n\n[license]\nspdx = \"GPL-2.0-only\"\n";
        let root = data_tree(
            "two-probes",
            &[
                ("plugins/probe/plugin.toml", plugin),
                ("oems/x/vendor.toml", member),
                ("oems/x/plugins/probe/plugin.toml", plugin),
            ],
        );
        let index = VendorIndex::from_dir(&root).unwrap();
        let home = Home::new(root.join("home"));
        let err = match HookPlugins::load(&project, &home, &index) {
            Ok(found) => panic!("{:?}", found.plugins),
            Err(err) => err,
        };
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("trust.conflict"),
            "{err:#}"
        );
        let text = format!("{err:#}");
        assert!(
            text.contains("plugin probe is declared more than once in the vendor working tree: vendor lunar at plugins/probe, vendor lunar-x at oems/x/plugins/probe"),
            "{text}"
        );
        // One of them alone is read.
        std::fs::write(
            root.join("oems/x/vendor.toml"),
            member.replace("oems/x/plugins/probe", "oems/x/plugins/xprobe"),
        )
        .unwrap();
        let index = VendorIndex::from_dir(&root).unwrap();
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        let names: Vec<&str> = found
            .plugins
            .iter()
            .map(|p| p.plugin.name.as_str())
            .collect();
        assert_eq!(names, ["probe", "xprobe"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A plugin.toml of `name` with `extra` (hooks, keys) and an entry.
    fn bound_manifest(name: &str, extra: &str) -> String {
        format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\n{extra}\n[entry]\nexec = [\"run.sh\"]\n"
        )
    }

    /// The tree of [`data_tree`] with bindings: the root's plugin `probe`
    /// and the member's plugin `xprobe` have plan and configure hooks;
    /// `core/a` and `core/z` name probe, `oems/x/b` names xprobe and
    /// `core/c` names no plugin. `files` go on top.
    fn bound_tree(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let hooks = "hooks = [\"plan\", \"configure\"]\n";
        let named = |plugin: &str| format!("plugin = \"{plugin}\"\n{FEATURE}");
        let base = [
            ("plugins/probe/plugin.toml", bound_manifest("probe", hooks)),
            (
                "oems/x/plugins/xprobe/plugin.toml",
                bound_manifest("xprobe", hooks),
            ),
            ("core/a/manifest.toml", named("probe")),
            ("core/z/manifest.toml", named("probe")),
            ("core/c/manifest.toml", FEATURE.to_string()),
            ("oems/x/b/manifest.toml", named("xprobe")),
        ];
        let mut all: Vec<(&str, &str)> = base.iter().map(|(p, t)| (*p, t.as_str())).collect();
        all.extend_from_slice(files);
        data_tree(name, &all)
    }

    /// A project plugin `name` with `extra` (hooks, keys), in `dir`.
    fn project_plugin(dir: &Path, name: &str, extra: &str) -> Plugin {
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let text = bound_manifest(name, extra);
        std::fs::write(dir.join(super::super::MANIFEST_FILE), &text).unwrap();
        super::super::discover::parse(&dir, text, Origin::Project).unwrap()
    }

    /// The features of a build of [`bound_tree`] as the hooks get them:
    /// each with the option `level`, `core/c` replacing module `m_c`.
    fn bound_features() -> Vec<HookFeature> {
        let mut features = vec![
            feature("core/a", "lunar", &[("level", "int")]),
            feature("core/c", "lunar", &[("level", "int")]),
            feature("core/z", "lunar", &[("level", "int")]),
            feature("oems/x/b", "lunar-x", &[("level", "int")]),
        ];
        features[1].replaces_modules = vec!["m_c".to_string()];
        features
    }

    /// What the plan or configure hook (`stage`) of `plugin` answers with
    /// `result`, as lunar checks it in a build of `features` from `index`.
    fn answered(
        index: &VendorIndex,
        plugin: &Plugin,
        stage: Stage,
        features: &[HookFeature],
        result: HookResult,
    ) -> Result<HookOutput> {
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(std::env::temp_dir().join("lunar-hook-bound-home"));
        let env = HookEnv {
            home: &home,
            index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let input = HookInput {
            stage,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features,
            sets: &[],
            groups: &[],
        };
        let context = context_for(&env, plugin, &input).unwrap();
        check_result(&env, plugin, &context, &input, result)
    }

    /// [`answered`] for a plan hook that selects `id`.
    fn selects(index: &VendorIndex, plugin: &Plugin, id: &str) -> Result<HookOutput> {
        answered(
            index,
            plugin,
            Stage::Plan,
            &bound_features(),
            HookResult {
                schema_version: HOOK_SCHEMA_VERSION,
                select: Some(vec![id.to_string()]),
                ..HookResult::default()
            },
        )
    }

    /// [`answered`] for a configure hook that sets option `level` of `id`.
    fn configures(index: &VendorIndex, plugin: &Plugin, id: &str) -> Result<HookOutput> {
        answered(
            index,
            plugin,
            Stage::Configure,
            &bound_features(),
            HookResult {
                schema_version: HOOK_SCHEMA_VERSION,
                options: Some(
                    [(
                        id.to_string(),
                        [("level".to_string(), serde_json::json!(1))].into(),
                    )]
                    .into(),
                ),
                ..HookResult::default()
            },
        )
    }

    /// Asserts that `result` fails with `plugin.hook_failed` and `wanted`.
    fn refused_with(result: Result<HookOutput>, wanted: &str) {
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.hook_failed"),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains(wanted), "{wanted}: {err:#}");
    }

    #[test]
    fn a_vendor_plugin_selects_and_configures_only_the_features_that_name_it() {
        let root = bound_tree("drives", &[]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let xprobe = vendor_plugin(&root, "oems/x/plugins/xprobe", "lunar-x");
        // Its own feature.
        assert_eq!(
            selects(&index, &probe, "core/a").unwrap().select,
            ["core/a"]
        );
        assert!(
            configures(&index, &probe, "core/a").unwrap().options["core/a"].contains_key("level")
        );
        // Another vendor's plugin selects a feature that names probe (the
        // member's xprobe may select the root's features) and configures
        // one that names xprobe (the root's probe sees the member's).
        refused_with(
            selects(&index, &xprobe, "core/a"),
            "it selects core/a, which names plugin probe",
        );
        refused_with(
            configures(&index, &probe, "oems/x/b"),
            "it sets options of oems/x/b, which names plugin xprobe",
        );
        assert!(configures(&index, &xprobe, "oems/x/b").is_ok());
        // A feature that names no plugin.
        refused_with(
            selects(&index, &probe, "core/c"),
            "it selects core/c, which names no plugin; a vendor's plugin selects and configures only features that name it",
        );
        refused_with(
            configures(&index, &probe, "core/c"),
            "it sets options of core/c, which names no plugin; a vendor's plugin selects and configures only features that name it",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vendor_plugin_on_a_feature_of_its_vendor_that_names_no_plugin_hints_at_an_old_vendor() {
        let root = bound_tree("old-vendor", &[]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let xprobe = vendor_plugin(&root, "oems/x/plugins/xprobe", "lunar-x");
        // core/c's vendor declares probe: a vendor of this lunar would
        // have core/c name it.
        let older = "(a vendor older than this lunar: update the vendor and lock it again)";
        for result in [
            selects(&index, &probe, "core/c"),
            configures(&index, &probe, "core/c"),
        ] {
            refused_with(result, older);
        }
        // The member's xprobe is no plugin of core/c's vendor.
        let err = format!("{:#}", selects(&index, &xprobe, "core/c").unwrap_err());
        assert!(
            err.contains("it selects core/c, which names no plugin") && !err.contains(older),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plugin_reads_the_replaced_modules_of_a_feature_it_does_not_drive() {
        let root = bound_tree("reads", &[]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let features = bound_features();
        let context = context_for(
            &env,
            &probe,
            &HookInput {
                stage: Stage::Plan,
                profile: Some("p"),
                branch: "android14-6.1",
                device: None,
                keys: &keys,
                features: &features,
                sets: &[],
                groups: &[],
            },
        )
        .unwrap();
        let c = context.features.iter().find(|f| f.id == "core/c").unwrap();
        assert_eq!(c.replaces_modules, ["m_c"]);
        assert!(!context.targets.contains(&"core/c".to_string()));
        refused_with(selects(&index, &probe, "core/c"), "it selects core/c");
        refused_with(
            configures(&index, &probe, "core/c"),
            "it sets options of core/c",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_plugin_acts_only_on_features_that_name_no_plugin() {
        let root = bound_tree("project", &[]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let own = project_plugin(
            &root.join("own"),
            "mine",
            "hooks = [\"plan\", \"configure\"]\n",
        );
        assert_eq!(selects(&index, &own, "core/c").unwrap().select, ["core/c"]);
        assert!(configures(&index, &own, "core/c").is_ok());
        refused_with(
            selects(&index, &own, "core/a"),
            "it selects core/a, which names plugin probe",
        );
        refused_with(
            configures(&index, &own, "core/a"),
            "it sets options of core/a, which names plugin probe",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plugin_of_a_vendor_without_features_acts_only_on_features_that_name_no_plugin() {
        let root = bound_tree(
            "featureless-bound",
            &[(
                "tools/extra/plugin.toml",
                &bound_manifest("extra", "hooks = [\"plan\", \"configure\"]\n"),
            )],
        );
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let extra = extras_plugin(&root, "tools/extra");
        attach_extras(&mut index, "requires = [\"lunar\"]\n", &["lunar"], &extra);
        assert_eq!(
            selects(&index, &extra, "core/c").unwrap().select,
            ["core/c"]
        );
        assert!(configures(&index, &extra, "core/c").is_ok());
        refused_with(
            selects(&index, &extra, "core/a"),
            "it selects core/a, which names plugin probe",
        );
        refused_with(
            configures(&index, &extra, "core/a"),
            "it sets options of core/a, which names plugin probe",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plugin_of_a_vendor_without_features_named_like_the_bound_plugin_does_not_drive_it() {
        let mut project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        project.config.plugins.paths = Vec::new();
        let root = bound_tree(
            "featureless-same-name",
            &[(
                "tools/probe/plugin.toml",
                &bound_manifest("probe", "hooks = [\"plan\", \"configure\"]\n"),
            )],
        );
        let mut index = VendorIndex::from_dir(&root).unwrap();
        let same = extras_plugin(&root, "tools/probe");
        attach_extras(&mut index, "requires = [\"lunar\"]\n", &["lunar"], &same);
        // Its name is the one core/a names, but it is not the plugin that
        // core/a's vendor declares.
        assert!(!drives(&index, &same, "core/a"));
        assert!(targets_of(&index, &same, &Scope::of(&index, &same)).is_empty());
        refused_with(
            selects(&index, &same, "core/a"),
            "it selects core/a, which names plugin probe",
        );
        // A build does not pick one of the two declarations of the name.
        let home = Home::new(root.join("home"));
        let err = HookPlugins::load(&project, &home, &index).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("trust.conflict"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_plan_and_configure_contexts_name_the_targets_of_the_plugin_that_runs() {
        // oems/x/c names probe, which its vendor does not declare.
        let named = format!("plugin = \"probe\"\n{FEATURE}");
        let root = bound_tree("targets", &[("oems/x/c/manifest.toml", &named)]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let clean = bound_tree("targets-own", &[]);
        let clean_index = VendorIndex::from_dir(&clean).unwrap();
        let clean_env = HookEnv {
            home: &Home::new(clean.join("home")),
            index: &clean_index,
            registry: &Registry::default(),
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let home = Home::new(root.join("home"));
        let env = HookEnv {
            home: &home,
            index: &index,
            registry: &registry,
            lunar_exe: Path::new("/nonexistent/lunar"),
            bwrap: None,
        };
        let mut features = bound_features();
        features.push(feature("elsewhere/c", "other", &[]));
        let probe = vendor_plugin(&root, "plugins/probe", LUNAR_VENDOR);
        let xprobe = vendor_plugin(&root, "oems/x/plugins/xprobe", "lunar-x");
        // A project plugin of the same name overrides probe and drives
        // what names probe.
        let own = project_plugin(
            &root.join("own"),
            "probe",
            "hooks = [\"plan\", \"configure\"]\n",
        );
        let other = project_plugin(
            &root.join("own"),
            "mine",
            "hooks = [\"plan\", \"configure\"]\n",
        );
        for stage in [Stage::Plan, Stage::Configure] {
            let input = HookInput {
                stage,
                profile: Some("p"),
                branch: "android14-6.1",
                device: None,
                keys: &keys,
                features: &features,
                sets: &[],
                groups: &[],
            };
            let context = |plugin: &Plugin| context_for(&env, plugin, &input).unwrap();
            // Sorted, and without oems/x/c, which names probe but whose
            // vendor does not declare it.
            let probe_context = context(&probe);
            assert_eq!(probe_context.targets, ["core/a", "core/z"], "{stage}");
            assert_eq!(context(&xprobe).targets, ["oems/x/b"], "{stage}");
            let clean_context = |plugin: &Plugin| context_for(&clean_env, plugin, &input).unwrap();
            assert_eq!(clean_context(&own).targets, ["core/a", "core/z"], "{stage}");
            assert!(clean_context(&other).targets.is_empty(), "{stage}");
            // The features are those of the scope, as before: not only the
            // targets.
            let ids: Vec<&str> = probe_context
                .features
                .iter()
                .map(|f| f.id.as_str())
                .collect();
            assert_eq!(ids, ["core/a", "core/c", "core/z", "oems/x/b"], "{stage}");
            let text = serde_json::to_value(&probe_context).unwrap();
            assert_eq!(
                text["targets"],
                serde_json::json!(["core/a", "core/z"]),
                "{stage}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&clean);
    }

    #[test]
    fn a_project_plugin_that_overrides_the_bound_plugin_drives_its_features() {
        let root = bound_tree("override-full", &[]);
        let index = VendorIndex::from_dir(&root).unwrap();
        let own = project_plugin(
            &root.join("own"),
            "probe",
            "hooks = [\"plan\", \"configure\"]\n",
        );
        assert!(
            crate::build::binding::override_problems(&index, std::slice::from_ref(&own)).is_empty()
        );
        assert!(drives(&index, &own, "core/a"));
        assert_eq!(selects(&index, &own, "core/a").unwrap().select, ["core/a"]);
        assert!(configures(&index, &own, "core/a").is_ok());
        // Not the features that name another plugin.
        refused_with(
            selects(&index, &own, "oems/x/b"),
            "it selects oems/x/b, which names plugin xprobe",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_plugin_that_overrides_the_bound_plugin_must_be_able_to_drive_its_features() {
        let key = |hooks: &str, selected: &str| {
            format!(
                "hooks = [{hooks}]\ntable = \"t\"\n\n[keys.\"t.on\"]\ntype = \"bool\"\ndefault = false\ndescription = \"d\"\nsince = \"1.0.0\"\nselects = [{selected}]\n"
            )
        };
        // The vendor's probe selects core/a and core/z with a key and
        // configures them.
        let vendor_probe = bound_manifest("probe", &key("\"configure\"", "\"core/a\", \"core/z\""));
        let root = bound_tree(
            "override-partial",
            &[("plugins/probe/plugin.toml", &vendor_probe)],
        );
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        let own = root.join("own");
        let problems = |extra: &str| {
            let plugin = project_plugin(&own, "probe", extra);
            crate::build::binding::override_problems(&index, &[plugin]).join("\n")
        };
        // Without hooks.
        let found = problems("");
        assert!(
            found.contains("the project's plugin probe")
                && found.contains("overrides the plugin probe that core/a names, and it cannot drive core/a: plugin probe has no plan, configure or embed hook"),
            "{found}"
        );
        // Only configure, and no key that selects the features.
        let found = problems("hooks = [\"configure\"]\n");
        assert!(
            found.contains("cannot drive core/a: plugin probe has no plan hook and no key whose selects lists core/a")
                && found.contains("cannot drive core/z: plugin probe has no plan hook and no key whose selects lists core/z"),
            "{found}"
        );
        // Only configure, keeping the key that selects them.
        assert_eq!(
            problems(&key("\"configure\"", "\"core/a\", \"core/z\"")),
            ""
        );
        // The build refuses to load such an override.
        let mut project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        project_plugin(&own, "probe", "hooks = [\"configure\"]\n");
        project.config.plugins.paths = vec![own.display().to_string()];
        let err = HookPlugins::load(&project, &Home::new(root.join("home")), &index).unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("config.invalid"),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("cannot drive core/a"),
            "{err:#}"
        );
        // Dropping core/z from it.
        let found = problems(&key("\"configure\"", "\"core/a\""));
        assert!(
            !found.contains("drive core/a")
                && found.contains("cannot drive core/z: plugin probe has no plan hook and no key whose selects lists core/z"),
            "{found}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_plugin_that_overrides_an_embed_plugin_leaves_its_targets_unwritten() {
        let mut project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = bound_tree(
            "override-embed",
            &[
                (
                    "plugins/probe/plugin.toml",
                    &bound_manifest("probe", "hooks = [\"plan\", \"configure\", \"embed\"]\n"),
                ),
                ("core/a/build.toml", "[flags]\ngenerated = [\"x.h\"]\n"),
            ],
        );
        let index = VendorIndex::from_dir(&root).unwrap();
        let home = Home::new(root.join("home"));
        let own = root.join("own");
        project_plugin(&own, "probe", "hooks = [\"plan\", \"configure\"]\n");
        project.config.plugins.paths = vec![own.display().to_string()];
        let found = HookPlugins::load(&project, &home, &index).unwrap();
        let lines = found.embed_assignment(&index, &["core/a"]).unwrap_err();
        assert_eq!(
            lines,
            [format!(
                "core/a names the embed plugin probe for its generated entries, and its embed plugin probe (plugins/probe) is shadowed by the project's plugin at {}",
                own.join("probe").display()
            )]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The plugin.toml of the fixture with plan and configure hooks and the
    /// bool key `hf.on` that selects `core/a`.
    const KEYED_FIXTURE: &str = "name = \"hook-fixture\"\nschema = 1\nversion = \"1.0.0\"\nhooks = [\"plan\", \"configure\"]\npermission = \"sandbox\"\ntable = \"hf\"\n\n[keys.\"hf.on\"]\ntype = \"bool\"\ndefault = false\ndescription = \"d\"\nsince = \"1.0.0\"\nselects = [\"core/a\"]\n\n[entry]\nexec = [\"run.sh\"]\n";

    /// [`hook_tree`] with [`KEYED_FIXTURE`] and `core/a` naming the fixture.
    fn keyed_tree(name: &str) -> std::path::PathBuf {
        let root = hook_tree(name);
        std::fs::write(root.join("plugins/hook-fixture/plugin.toml"), KEYED_FIXTURE).unwrap();
        bind(&root, "core/a", "hook-fixture");
        root
    }

    /// Asserts that `result` failed because a plugin.toml changed after the
    /// index read it.
    fn changed_since_indexed<T>(result: Result<T>, what: &str) {
        let Err(err) = result else {
            panic!("{what}: a changed plugin.toml was used");
        };
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.hook_failed"),
            "{what}: {err:#}"
        );
        assert!(
            format!("{err:#}").contains(
                "plugin hook-fixture (vendor lunar: plugins/hook-fixture): its plugin.toml changed after lunar indexed the vendor source"
            ),
            "{what}: {err:#}"
        );
    }

    #[test]
    fn a_plugin_toml_that_changes_after_indexing_is_refused() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = keyed_tree("snapshot");
        let index = VendorIndex::from_dir(&root).unwrap();
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        let home = Home::new(root.join("home"));
        // As indexed.
        HookPlugins::load(&project, &home, &index).unwrap();
        Registry::for_build(&project, &index).unwrap();
        let file = root.join("plugins/hook-fixture/plugin.toml");
        for (what, from, to) in [
            ("name", "name = \"hook-fixture\"", "name = \"hook-fixturf\""),
            (
                "hooks",
                "hooks = [\"plan\", \"configure\"]",
                "hooks = [\"plan\"]",
            ),
            ("selects", "selects = [\"core/a\"]", "selects = []"),
        ] {
            let changed = KEYED_FIXTURE.replace(from, to);
            assert_ne!(changed, KEYED_FIXTURE);
            std::fs::write(&file, changed).unwrap();
            changed_since_indexed(HookPlugins::load(&project, &home, &index), what);
            std::fs::write(&file, KEYED_FIXTURE).unwrap();
        }
        // The keys read the same snapshot.
        std::fs::write(
            &file,
            KEYED_FIXTURE.replace("selects = [\"core/a\"]", "selects = []"),
        )
        .unwrap();
        changed_since_indexed(Registry::for_build(&project, &index), "keys");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_build_reads_no_plugin_toml_of_the_working_tree() {
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = keyed_tree("snapshot-locked");
        let commit = commit_all(&root);
        let index = VendorIndex::from_commit(&std::env::temp_dir(), &root, &commit).unwrap();
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        // The working tree next to the locked commit changes.
        std::fs::write(
            root.join("plugins/hook-fixture/plugin.toml"),
            KEYED_FIXTURE.replace("hooks = [\"plan\", \"configure\"]", "hooks = [\"plan\"]"),
        )
        .unwrap();
        let home = Home::new(root.join("home"));
        // The plugins come from the indexed commit: the load gets past the
        // snapshot to the lock, which the fixture locks at another commit.
        let err = match HookPlugins::load(&project, &home, &index) {
            Ok(_) => panic!("loaded from a lock that differs"),
            Err(err) => err,
        };
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("vendor.lock_mismatch"),
            "{err:#}"
        );
        Registry::for_build(&project, &index).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_load_checks_the_plugin_toml_of_the_locked_clone_against_the_index() {
        use std::io::Write;
        let root = keyed_tree("snapshot-clone");
        let commit = commit_all(&root);
        let tmp = std::env::temp_dir();
        let index = VendorIndex::from_commit(&tmp, &root, &commit).unwrap();
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        // The project's clone holds the locked commit, but its object of
        // the plugin.toml now reads otherwise: a stale or edited copy.
        let clone = root.with_extension("clone");
        let _ = std::fs::remove_dir_all(&clone);
        copy_dir(&root, &clone);
        let file = format!("{commit}:plugins/hook-fixture/plugin.toml");
        let blob = crate::infra::git::run_in(&tmp, &root, &["rev-parse", &file]).unwrap();
        let blob = blob.trim();
        let object = clone.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        let changed = format!("{KEYED_FIXTURE}# changed\n");
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(format!("blob {}\0{changed}", changed.len()).as_bytes())
            .unwrap();
        std::fs::remove_file(&object).unwrap();
        std::fs::write(&object, encoder.finish().unwrap()).unwrap();
        // A project that locks that commit in that clone.
        let dir = root.with_extension("project");
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&workspace().join("tests/fixtures/project"), &dir);
        let toml = std::fs::read_to_string(dir.join("lunar.toml")).unwrap();
        let local = "local = \"../../../../lunarkernel_vendor_oss\"";
        assert!(toml.contains(local));
        // The clone is next to the project directory.
        let name = clone.file_name().unwrap().to_str().unwrap();
        let toml = toml.replace(local, &format!("local = \"../{name}\""));
        std::fs::write(dir.join("lunar.toml"), toml).unwrap();
        let lock = std::fs::read_to_string(dir.join("lunar.lock")).unwrap();
        let locked = "9b5b1e77c2828bf19ebc15f52f6aa7eb2ef5006d";
        assert!(lock.contains(locked));
        std::fs::write(dir.join("lunar.lock"), lock.replace(locked, &commit)).unwrap();
        let project = Project::load(&dir).unwrap();
        let home = Home::new(root.join("home"));
        changed_since_indexed(
            HookPlugins::load(&project, &home, &index),
            "the locked clone",
        );
        for path in [&root, &clone, &dir] {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    #[test]
    fn a_remembered_hook_answer_still_checks_the_snapshot_first() {
        let Some(bwrap) = test_bwrap("a_remembered_hook_answer_still_checks_the_snapshot") else {
            return;
        };
        let project = Project::load(&workspace().join("tests/fixtures/project")).unwrap();
        let root = keyed_tree("snapshot-memo");
        answer(
            &root,
            "plan.json",
            r#"{"schema_version": 2, "select": ["core/a"]}"#,
        );
        let home = Home::new(root.join("home"));
        let registry = Registry::default();
        let keys = CheckedKeys::default();
        let features = [feature("core/a", "lunar", &[])];
        let input = HookInput {
            stage: Stage::Plan,
            profile: Some("p"),
            branch: "android14-6.1",
            device: None,
            keys: &keys,
            features: &features,
            sets: &[],
            groups: &[],
        };
        let run = |index: &VendorIndex, bwrap: &Bwrap| -> Result<Vec<HookOutput>> {
            let plugins = HookPlugins::load(&project, &home, index)?;
            let env = HookEnv {
                home: &home,
                index,
                registry: &registry,
                lunar_exe: Path::new("/nonexistent/lunar"),
                bwrap: Some(bwrap.clone()),
            };
            run_stage(&env, &plugins, &input)
        };
        let index = VendorIndex::from_dir(&root).unwrap();
        let ran = run(&index, &bwrap).unwrap();
        assert_eq!(ran[0].select, ["core/a"]);
        // The same run answers from the memo: no bubblewrap starts.
        let gone = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        assert_eq!(run(&index, &gone).unwrap(), ran);
        // An index of another text of the plugin.toml, and the working tree
        // back at the remembered one: the memo would answer, but the
        // snapshot differs.
        let file = root.join("plugins/hook-fixture/plugin.toml");
        std::fs::write(&file, format!("{KEYED_FIXTURE}# changed\n")).unwrap();
        let other = VendorIndex::from_dir(&root).unwrap();
        std::fs::write(&file, KEYED_FIXTURE).unwrap();
        changed_since_indexed(run(&other, &gone), "memo");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "approvals_tests.rs"]
mod approvals_tests;
