// SPDX-License-Identifier: Apache-2.0
//! Plugins that a vendor repository brings: the directories that `plugins`
//! of its vendor.toml lists, read at the vendor commit of lunar.lock.
//! `lunar vendor lock` locks each in the lock's `plugin` table with that
//! commit and its permission; trust.toml caps the permission for the
//! vendor's repository ([`crate::config::trust::check`]). A declared plugin
//! runs only as the lock records it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};

use super::discover::check_named;
use super::{MANIFEST_FILE, Manifest, Origin, Plugin};
use crate::build::index::{VendorIndex, cat_files_if_present, parse_vendor_manifest, vendor_error};
use crate::build::problem::{Problem, codes};
use crate::build::vendor::{LinkInExport, LockedCommit, archive, locked_commit_of, locked_single};
use crate::build::vendor_manifest::{
    IndexedVendor, VENDOR_FILE, VendorSet, member_file, plugin_dirs, vendors_of,
};
use crate::config::lock::{LOCK_FILE, Lock, LockedPlugin};
use crate::config::trust::{PluginLevel, TrustUse};
use crate::config::{Project, VendorEntry};
use crate::infra::error::{ConfigError, location};
use crate::infra::git;
use crate::infra::home::{Home, remove_tree};

/// Whether `path` is a plugin directory a vendor may list: a relative path
/// of names of ASCII letters, digits, `.`, `_` and `-`, without empty,
/// `.`, `..` or `.git` parts.
pub fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part != ".git"
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// One plugin that a vendor's vendor.toml declares, read at a commit.
#[derive(Debug, Clone)]
pub struct Declared {
    /// `vendor:<id>` (the vendor ID of lunar.toml).
    pub from: String,
    /// The vendor whose vendor.toml lists it (the root vendor or a
    /// member).
    pub vendor: String,
    /// The plugin directory in the repository.
    pub path: String,
    pub commit: String,
    pub manifest: Manifest,
    /// The text of its plugin.toml.
    pub text: String,
}

impl Declared {
    /// Its entry in the lock's `plugin` table.
    pub fn locked(&self) -> LockedPlugin {
        lock_row(&self.manifest, &self.from, &self.path, &self.commit)
    }

    fn origin(&self, url: &str) -> Origin {
        Origin::Vendor {
            id: self
                .from
                .strip_prefix("vendor:")
                .unwrap_or(&self.from)
                .to_string(),
            owner: self.vendor.clone(),
            url: url.to_string(),
            path: self.path.clone(),
            commit: self.commit.clone(),
        }
    }
}

/// The lock row of the plugin `manifest` that `from` (`vendor:<id>`)
/// declares at `path` in its repository at `commit`: what `lunar vendor
/// lock` writes and a locked run compares with.
pub fn lock_row(manifest: &Manifest, from: &str, path: &str, commit: &str) -> LockedPlugin {
    LockedPlugin {
        name: manifest.name.clone(),
        from: from.to_string(),
        path: path.to_string(),
        commit: commit.to_string(),
        permission: manifest.effective_permission(),
        scope: Vec::new(),
        hooks: manifest.hooks.clone(),
        gates: manifest.gates.clone(),
        inspect: manifest.inspect.clone(),
    }
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// A plugin that vendor.toml declares but that is not
/// used, because the project's plugin of that name wins (project
/// override). It is neither locked nor extracted, so its declaration
/// needs no trust and takes no part in a conflict.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Shadowed {
    pub name: String,
    /// `vendor:<id>`.
    pub from: String,
    /// The plugin directory in the repository.
    pub path: String,
    /// The directory of the plugin that wins.
    pub by: PathBuf,
}

impl Shadowed {
    /// The note that says which plugin wins.
    pub fn note(&self) -> String {
        format!(
            "plugin {} of {} ({}) is not used: the project's plugin of that name at {} wins (project override)",
            self.name,
            self.from,
            self.path,
            self.by.display()
        )
    }
}

/// Why a declared or locked plugin cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenKind {
    /// It cannot be extracted from the locked commit.
    NotExtracted,
    /// lunar.lock records it, but no vendor declares it any more.
    NotDeclared,
}

/// A declared or locked plugin that cannot be used: it cannot be
/// extracted from the locked commit, or no vendor declares it any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub name: String,
    /// `vendor:<id>`.
    pub from: String,
    pub path: String,
    pub reason: String,
    pub kind: BrokenKind,
}

impl Broken {
    /// The note that says the plugin is left out, and why.
    pub fn note(&self) -> String {
        match self.kind {
            BrokenKind::NotExtracted => format!(
                "plugin {} of {} ({}) is left out: it cannot be extracted from the locked commit: {}",
                self.name, self.from, self.path, self.reason
            ),
            BrokenKind::NotDeclared => format!(
                "plugin {} of {} ({}) is left out: {}",
                self.name, self.from, self.path, self.reason
            ),
        }
    }

    /// The error for `plugin show` or `plugin run` naming it.
    pub fn error(&self) -> ConfigError {
        match self.kind {
            BrokenKind::NotExtracted => not_extracted(self),
            BrokenKind::NotDeclared => ConfigError::new(format!(
                "plugin {} of {} ({}) does not run: {}",
                self.name, self.from, self.path, self.reason
            ))
            .with_at(location(LOCK_FILE, None, Some(&format!("plugin {}", self.name))))
            .with_code("plugin.not_locked")
            .with_why(
                "a vendor's plugin runs only as lunar.lock records it, and only while the vendor's vendor.toml declares it",
            )
            .with_hint("lock the vendor again, which locks the plugins its vendor.toml declares, and confirm the change")
            .with_next("lunar vendor lock"),
        }
    }
}

/// The plugins that vendor.toml declares at a commit:
/// those that are used, and those that the project's plugins override.
#[derive(Debug, Clone, Default)]
pub struct Declarations {
    pub plugins: Vec<Declared>,
    pub shadowed: Vec<Shadowed>,
    /// The IDs of the vendors whose vendor.toml was read: the root vendor
    /// and its members.
    pub vendors: Vec<String>,
    /// The `requires` entries with `features = false` of those vendors.
    pub plugin_vendor_deps: Vec<crate::build::vendor_manifest::PluginVendorDep>,
    /// Those vendors as read, for resolving their `requires` with the
    /// vendors of the other repositories with features.
    pub indexed: Vec<IndexedVendor>,
}

/// The plugin.toml of each of `shadowed` at `commit` of the clone `repo`,
/// for the checks of what the vendor declares; one that cannot be read or
/// parsed is left out, as the build never uses it.
pub fn shadowed_manifests(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    shadowed: &[Shadowed],
) -> Vec<Manifest> {
    shadowed
        .iter()
        .filter_map(|s| {
            let file = format!("{}/{MANIFEST_FILE}", s.path);
            let text =
                git::locked_output(tmp, repo, &["show", &format!("{commit}:{file}")]).ok()?;
            let label = PathBuf::from(format!("vendor at {}: {}", short(commit), s.path));
            check_named(&label, &s.name, &String::from_utf8_lossy(&text)).ok()
        })
        .collect()
}

/// The error for a project plugin that overrides a vendor plugin which
/// answers `scan` (or is named `runtime_plugin`, the plugin of the Rust
/// runtime): the scan gates are the vendor's, and a project plugin never
/// stands in for that plugin, with hooks or without (`lunar vendor lock`
/// refuses to write such a lock).
pub fn no_shadowed_scan(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    shadowed: &[Shadowed],
    runtime_plugin: Option<&str>,
) -> Result<()> {
    let manifests = shadowed_manifests(tmp, repo, commit, shadowed);
    for s in shadowed {
        let scan = manifests
            .iter()
            .any(|m| m.name == s.name && m.hooks.contains(&lunar_plugin_api::Stage::Scan));
        if scan || runtime_plugin == Some(s.name.as_str()) {
            return Err(ConfigError::new(format!(
                "the project's plugin {} at {} has the name of plugin {} of {} ({}), which answers scan for the Rust runtime; a project plugin never stands in for it",
                s.name,
                s.by.display(),
                s.name,
                s.from,
                s.path
            ))
            .with_hint("rename the project's plugin (its directory and name in plugin.toml)")
            .into());
        }
    }
    Ok(())
}

/// The plugins that the vendor.toml files of the vendor repository
/// declare at `commit` of the clone `repo` of the vendor `vendor` (the ID
/// of lunar.toml): those of the root vendor and of each member it lists;
/// none without vendor.toml. A declared directory whose name (its last
/// part, which a plugin's name must be) one of `own` has is overridden
/// and not read further. Any other listed directory without a valid
/// plugin.toml is an error, and so is a vendor.toml that the index would
/// refuse (a member's that does not parse, say). The `requires` of the
/// vendors are not resolved here: they may name vendors of another
/// repository with features, and the project's index resolves them
/// across every repository ([`VendorIndex::compose`]).
///
/// [`VendorIndex::compose`]: crate::build::index::VendorIndex::compose
pub fn declared(
    tmp: &Path,
    repo: &Path,
    vendor: &str,
    commit: &str,
    own: impl FnOnce() -> Result<Vec<Plugin>>,
) -> Result<Declarations> {
    let listed = git::locked_output(
        tmp,
        repo,
        &["ls-tree", "--name-only", commit, "--", VENDOR_FILE],
    )
    .with_context(|| format!("cannot read vendor commit {commit} in {}", repo.display()))?;
    if listed.is_empty() {
        return Ok(Declarations::default());
    }
    let bytes = git::locked_output(tmp, repo, &["show", &format!("{commit}:{VENDOR_FILE}")])?;
    let manifest = parse_vendor_manifest(&bytes)?;
    let member_files: Vec<String> = manifest.members.iter().map(|d| member_file(d)).collect();
    let texts = cat_files_if_present(tmp, repo, commit, &member_files)?;
    let VendorSet {
        vendors, problems, ..
    } = vendors_of(Some(&manifest), &texts, &[]);
    if !problems.is_empty() {
        return Err(vendor_error(problems));
    }
    let plugin_vendor_deps = crate::build::vendor_manifest::resolve(&vendors).plugin_vendor_deps;
    let mut out = declared_in(tmp, repo, vendor, commit, &vendors, own)?;
    out.plugin_vendor_deps = plugin_vendor_deps;
    out.indexed = vendors;
    Ok(out)
}

/// The IDs of the vendors that the repository with features `vendor` (the
/// ID of lunar.toml) declares at `commit` of its clone `repo`, as
/// [`declared`] reads them: its root vendor and its members, root first;
/// `vendor` alone without a root vendor.toml (lunar's repository). An
/// error when the commit, the root vendor.toml or a member's cannot be
/// read, or the index would refuse them.
pub fn vendor_ids_at(tmp: &Path, repo: &Path, vendor: &str, commit: &str) -> Result<Vec<String>> {
    let listed = git::locked_output(
        tmp,
        repo,
        &["ls-tree", "--name-only", commit, "--", VENDOR_FILE],
    )
    .with_context(|| format!("cannot read vendor commit {commit} in {}", repo.display()))?;
    if listed.is_empty() {
        return Ok(vec![vendor.to_string()]);
    }
    let bytes = git::locked_output(tmp, repo, &["show", &format!("{commit}:{VENDOR_FILE}")])?;
    let manifest = parse_vendor_manifest(&bytes)?;
    let member_files: Vec<String> = manifest.members.iter().map(|d| member_file(d)).collect();
    let texts = cat_files_if_present(tmp, repo, commit, &member_files)?;
    let VendorSet {
        vendors, problems, ..
    } = vendors_of(Some(&manifest), &texts, &[]);
    if !problems.is_empty() {
        return Err(vendor_error(problems));
    }
    let mut ids: Vec<String> = vendors.iter().map(|v| v.id().to_string()).collect();
    if ids.is_empty() {
        ids.push(vendor.to_string());
    }
    Ok(ids)
}

/// The plugins that the vendor without features `vendor` (the ID of
/// lunar.toml) declares at `commit` of its clone `repo`, as [`declared`]
/// reads them. Its root vendor.toml must exist, have no `namespace` (one
/// with a namespace is a repository with features at that commit, which
/// [`declared`] reads) and have the ID of lunar.toml.
pub fn declared_without_features(
    tmp: &Path,
    repo: &Path,
    vendor: &str,
    commit: &str,
    own: impl FnOnce() -> Result<Vec<Plugin>>,
) -> Result<Declarations> {
    declared_featureless(tmp, repo, vendor, commit, own).map(|(_, declarations)| declarations)
}

/// [`declared_without_features`] with the vendor's vendor.toml. A plugin
/// with an `embed` hook is an error: the vendor has no kernel features to
/// embed into.
pub fn declared_featureless(
    tmp: &Path,
    repo: &Path,
    vendor: &str,
    commit: &str,
    own: impl FnOnce() -> Result<Vec<Plugin>>,
) -> Result<(crate::build::vendor_manifest::VendorManifest, Declarations)> {
    let invalid = |message: String| -> anyhow::Error {
        ConfigError::new(format!(
            "{VENDOR_FILE} of vendor {vendor} at {}: {message}",
            short(commit)
        ))
        .with_at(location(VENDOR_FILE, None, None))
        .with_code("vendor.manifest_invalid")
        .with_hint("a vendor of lunar.toml without ref is a vendor without features: its vendor.toml has no namespace and lists its plugins (docs/en/spec/vendor.md)")
        .with_next("lunar vendor show")
        .into()
    };
    let listed = git::locked_output(
        tmp,
        repo,
        &["ls-tree", "--name-only", commit, "--", VENDOR_FILE],
    )
    .with_context(|| format!("cannot read vendor commit {commit} in {}", repo.display()))?;
    if listed.is_empty() {
        return Err(invalid(
            "missing; a vendor without features has a vendor.toml at its root".to_string(),
        ));
    }
    let bytes = git::locked_output(tmp, repo, &["show", &format!("{commit}:{VENDOR_FILE}")])?;
    let manifest = parse_vendor_manifest(&bytes)?;
    if manifest.has_features() {
        return Err(invalid(
            "namespace is set: at this commit the vendor is a repository with features, not a vendor without features".to_string(),
        ));
    }
    if manifest.id != vendor {
        return Err(invalid(format!(
            "id {:?} does not match the vendor {vendor:?} of lunar.toml",
            manifest.id
        )));
    }
    let vendors = [IndexedVendor {
        dir: String::new(),
        member_of: None,
        manifest,
    }];
    let declarations = declared_in(tmp, repo, vendor, commit, &vendors, own)?;
    let embedding: Vec<Problem> = declarations
        .plugins
        .iter()
        .filter(|d| d.manifest.hooks.contains(&lunar_plugin_api::Stage::Embed))
        .map(|d| {
            Problem::new(
                codes::E_VENDOR,
                None,
                format!("{}/{MANIFEST_FILE}", d.path),
                format!(
                    "vendor {vendor}: plugin {} lists the embed hook, but a vendor without features has no kernel features to embed into",
                    d.manifest.name
                ),
            )
        })
        .collect();
    if !embedding.is_empty() {
        return Err(vendor_error(embedding));
    }
    let [root] = vendors;
    Ok((root.manifest, declarations))
}

/// The plugins of `vendors` (read from `commit` of `repo`, the clone of
/// the vendor `vendor` of lunar.toml) at that commit.
fn declared_in(
    tmp: &Path,
    repo: &Path,
    vendor: &str,
    commit: &str,
    vendors: &[IndexedVendor],
    own: impl FnOnce() -> Result<Vec<Plugin>>,
) -> Result<Declarations> {
    let mut out = Declarations {
        vendors: vendors.iter().map(|v| v.id().to_string()).collect(),
        ..Declarations::default()
    };
    let dirs = plugin_dirs(vendors);
    if dirs.is_empty() {
        return Ok(out);
    }
    // The project's plugins, read only when the vendor declares one they
    // could override.
    let own = own()?;
    for (owner, path) in dirs {
        let dir_name = path.rsplit('/').next().unwrap_or(path);
        if let Some(winner) = own.iter().find(|p| p.name == dir_name) {
            out.shadowed.push(Shadowed {
                name: dir_name.to_string(),
                from: format!("vendor:{vendor}"),
                path: path.to_string(),
                by: winner.dir.clone(),
            });
            continue;
        }
        let listing = owner.file();
        let file = format!("{path}/{MANIFEST_FILE}");
        let text = git::locked_output(tmp, repo, &["show", &format!("{commit}:{file}")])
            .map_err(|_| {
                ConfigError::new(format!(
                    "{listing} of vendor {} at {}: plugins lists {path}, which has no {MANIFEST_FILE}",
                    owner.id(),
                    short(commit)
                ))
                .with_at(location(&listing, None, Some("plugins")))
                .with_code("vendor.manifest_invalid")
                .with_hint("list only plugin directories in plugins of vendor.toml (docs/en/spec/vendor.md)")
                .with_next("lunar vendor show")
            })?;
        let text = String::from_utf8_lossy(&text).into_owned();
        // Messages name the vendor, its commit and the directory; the
        // plugin's name is the last part of the directory (all of it for a
        // directory at the top of the repository), not of the label.
        let label = PathBuf::from(format!(
            "vendor {} at {}: {path}",
            owner.id(),
            short(commit)
        ));
        let manifest = check_named(&label, dir_name, &text)?;
        out.plugins.push(Declared {
            from: format!("vendor:{vendor}"),
            vendor: owner.id().to_string(),
            path: path.to_string(),
            commit: commit.to_string(),
            manifest,
            text,
        });
    }
    Ok(out)
}

/// `config.invalid` when the directory `dir` of the Rust plugin `declared`
/// (a `cargo` entry), extracted from its locked commit, has a Cargo build
/// input outside it, or a top-level `target` or `.git`
/// ([`super::cargo_inputs::outside_inputs`]), or when `locked`, the
/// problems of the locked commit's own tree ([`locked_cargo_entries`]), is
/// not empty: lunar builds only what it extracted, and the content key
/// covers only that.
pub(crate) fn cargo_inputs_checked(
    declared: &Declared,
    dir: &Path,
    locked: &[super::cargo_inputs::CargoInputProblem],
) -> Result<()> {
    if declared.manifest.entry.cargo.is_none() {
        return Ok(());
    }
    let problems: Vec<_> = super::cargo_inputs::outside_inputs(dir)?
        .into_iter()
        .chain(locked.iter().cloned())
        .collect();
    cargo_inputs_rejected(declared, problems)
}

/// `config.invalid` for the Cargo input `problems` of the Rust plugin
/// `declared` ([`cargo_inputs_checked`]), or `Ok` when there are none.
fn cargo_inputs_rejected(
    declared: &Declared,
    problems: Vec<super::cargo_inputs::CargoInputProblem>,
) -> Result<()> {
    let problems: std::collections::BTreeSet<_> = problems.into_iter().collect();
    let problems: Vec<_> = problems.into_iter().collect();
    let Some(first) = problems.first() else {
        return Ok(());
    };
    let file = |problem: &super::cargo_inputs::CargoInputProblem| {
        format!("{}/{}", declared.path, problem.file.display())
    };
    let key = (!first.key.is_empty()).then_some(first.key.as_str());
    Err(ConfigError::many(
        problems
            .iter()
            .map(|problem| {
                format!(
                    "plugin {} of {} at {}: {}",
                    declared.manifest.name,
                    declared.from,
                    short(&declared.commit),
                    if problem.key.is_empty() {
                        format!("{}: {}", file(problem), problem.detail)
                    } else {
                        format!("{}: {} {}", file(problem), problem.key, problem.detail)
                    },
                )
            })
            .collect(),
    )
    .with_at(location(file(first), None, key))
    .with_code("config.invalid")
    .with_why(
        "lunar builds a vendor's Rust plugin from its directory alone, extracted from the locked commit, and keys its build by that directory's files",
    )
    .with_hint(
        "keep every Cargo input of the plugin (path dependencies, workspace root and members, patches, build script, target paths) inside its directory, without a top-level target or .git, commit that to the vendor, and lock it again",
    )
    .with_next("lunar vendor lock")
    .into())
}

/// The entries of the plugin directory of `declared` in the tree of
/// `commit` of the clone `repo` ([`super::cargo_inputs::locked_entries`]).
fn locked_cargo_entries(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    declared: &Declared,
) -> Result<super::cargo_inputs::LockedEntries> {
    let listing = git::locked_output(
        tmp,
        repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit,
            "--",
            &declared.path,
        ],
    )
    .with_context(|| {
        format!(
            "cannot list plugin {} of {} at {} to check its Cargo inputs",
            declared.manifest.name,
            declared.from,
            short(commit)
        )
    })?;
    super::cargo_inputs::locked_entries(&listing, &declared.path)
}

/// The [`cargo_inputs_checked`] of each Rust plugin of `declarations`, at
/// `commit` of the clone `repo`, each extracted below `tmp` for the
/// check. A top-level `target` or `.git` in the locked tree stops the
/// lock before anything is extracted. Every plugin is extracted and
/// checked; any failure to read or extract one stops the lock, since its
/// inputs would be locked unchecked: a symbolic link in its export
/// ([`link_in_export`]) as much as any other.
pub(crate) fn cargo_inputs_of_declared(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    declarations: &Declarations,
) -> Result<()> {
    let rust: Vec<&Declared> = declarations
        .plugins
        .iter()
        .filter(|d| d.manifest.entry.cargo.is_some())
        .collect();
    if rust.is_empty() {
        return Ok(());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = tmp.join(format!("cargo-inputs-{}-{stamp}", std::process::id()));
    let _scratch = Scratch(dir.clone());
    for (count, d) in rust.into_iter().enumerate() {
        let locked = locked_cargo_entries(tmp, repo, commit, d)?;
        // The committed tree's own entries first: an export that leaves
        // out a link (`export-ignore`) must not hide them.
        cargo_inputs_rejected(d, locked.problems.clone())?;
        let one = dir.join(count.to_string());
        fs::create_dir_all(&one).with_context(|| format!("cannot create {}", one.display()))?;
        match archive(tmp, repo, commit, std::slice::from_ref(&d.path), &one) {
            Ok(()) => cargo_inputs_checked(d, &one.join(&d.path), &locked.problems)?,
            Err(err) => {
                if let Some(link) = err.downcast_ref::<LinkInExport>() {
                    let link = link.path().strip_prefix(&one).unwrap_or(link.path());
                    return Err(link_in_export(d, link));
                }
                return Err(err.context(format!(
                    "cannot extract plugin {} of {} at {} to check its Cargo inputs",
                    d.manifest.name,
                    d.from,
                    short(commit)
                )));
            }
        }
    }
    Ok(())
}

/// `config.invalid` for the Rust plugin `declared`, whose export holds the
/// symbolic link `link` (from the root of the repository): lunar cannot
/// extract the plugin, so it cannot check its Cargo inputs, and another
/// clone's export (`export-ignore` in its own attributes) may lack the
/// link and pass.
fn link_in_export(declared: &Declared, link: &Path) -> anyhow::Error {
    ConfigError::new(format!(
        "plugin {} of {} at {}: {} is a symbolic link; lunar extracts a plugin without links and cannot check its Cargo inputs",
        declared.manifest.name,
        declared.from,
        short(&declared.commit),
        link.display()
    ))
    .with_at(link.display().to_string())
    .with_code("config.invalid")
    .with_why(
        "lunar locks a vendor's Rust plugin only after it checked the Cargo inputs of the directory it extracted from the locked commit",
    )
    .with_hint(
        "remove the link from the plugin directory, or remove the plugin from the vendor's vendor.toml, commit that to the vendor, and lock it again",
    )
    .with_next("lunar vendor lock")
    .into()
}

/// The error for a project's plugin with a `cargo` entry: lunar builds
/// only a vendor's Rust plugins, which a lock pins.
pub(crate) fn no_cargo_entry(label: &Path, manifest: &Manifest) -> Result<()> {
    match &manifest.entry.cargo {
        None => Ok(()),
        Some(package) => Err(ConfigError::new(format!(
            "{}: entry.cargo {package:?}: only a vendor's plugin may have a cargo entry, which lunar builds; give a project's plugin a bin or exec entry",
            label.join(MANIFEST_FILE).display()
        ))
        .into()),
    }
}

/// The most of a `vendor.toml` or `plugin.toml` of a vendor working tree
/// that lunar reads during a build.
pub(crate) const TREE_FILE_LIMIT: u64 = 1 << 20;

pub(crate) fn read_working_manifest(
    root: &Path,
    file: &str,
    vendor: &VendorEntry,
    name: &str,
) -> Result<Option<Vec<u8>>, ConfigError> {
    match super::tree::read_below(root, Path::new(file), TREE_FILE_LIMIT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(working_tree_not_locked(
            name,
            &vendor.id,
            &vendor.url,
            PluginLevel::Sandbox,
            &format!(
                "{file}: {err}; lunar reads a plugin of a vendor working tree only through directories, never through a link or a special file"
            ),
        )),
    }
}

/// The lunar.toml entry of repository `repo` of `index` (a
/// [`VendorIndex::repository_of_vendor`]): lunar's for an index of lunar's
/// repository alone or built in memory, whatever its root vendor's ID,
/// as before there were several; the entry of `repo` otherwise, also for
/// an index of another repository alone.
pub(crate) fn repository_entry<'p>(
    project: &'p Project,
    index: &VendorIndex,
    repo: &str,
) -> Result<&'p VendorEntry, ConfigError> {
    if index.parts().iter().all(|part| part.is_main()) {
        return Ok(project.config.lunar_vendor());
    }
    project.config.vendor(repo).ok_or_else(|| {
        ConfigError::new(format!(
            "the vendor source holds the repository {repo}, which lunar.toml does not list"
        ))
        .with_code("vendor.unknown")
        .with_hint("read the vendor source of this project again")
        .with_next("lunar vendor show")
    })
}

/// A plugin directory that a vendor of an index declares, with where lunar
/// reads it ([`declared_dirs`]): always from the repository of the vendor
/// that declares it, never by its path, which the root vendor of another
/// repository may have anywhere in that repository.
#[derive(Debug, Clone)]
pub(crate) struct DeclaredDir<'i, 'p> {
    /// The vendor whose vendor.toml lists it.
    pub owner: &'i IndexedVendor,
    /// Its directory from the root of its repository.
    pub path: &'i str,
    /// Its plugin.toml, from the same root.
    pub file: String,
    /// The repository of `owner` as the index has it
    /// ([`VendorIndex::repository_of_vendor`]).
    pub repo: &'i str,
    /// The lunar.toml entry of that repository ([`repository_entry`]).
    pub entry: &'p VendorEntry,
    /// The working tree the index read that repository from: the plugin
    /// is read there in place. `None` for a commit (the index's text is
    /// read) and for an index built in memory.
    pub root: Option<&'i Path>,
}

impl DeclaredDir<'_, '_> {
    /// The last part of its directory, which the plugin's name must be.
    pub fn dir_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(self.path)
    }
}

/// The plugin directories that the vendors of `index` declare
/// ([`plugin_dirs`]), in that order, each with its repository.
pub(crate) fn declared_dirs<'i, 'p>(
    project: &'p Project,
    index: &'i VendorIndex,
) -> Result<Vec<DeclaredDir<'i, 'p>>, ConfigError> {
    plugin_dirs(&index.vendors)
        .into_iter()
        .map(|(owner, path)| {
            let repo = index.repository_of_vendor(owner.id());
            Ok(DeclaredDir {
                owner,
                path,
                file: format!("{path}/{MANIFEST_FILE}"),
                repo,
                entry: repository_entry(project, index, repo)?,
                root: index.dir_of(repo),
            })
        })
        .collect()
}

/// The plugin.toml texts of those of `dirs` that the index read from a
/// commit (or holds in memory), each from its own repository, by
/// `(repository, file)`; a file that is not there is left out.
pub(crate) fn indexed_texts(
    index: &VendorIndex,
    dirs: &[DeclaredDir],
) -> Result<BTreeMap<(String, String), Vec<u8>>> {
    let mut wanted: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for dir in dirs.iter().filter(|d| d.root.is_none()) {
        wanted.entry(dir.repo).or_default().push(dir.file.clone());
    }
    let mut out = BTreeMap::new();
    for (repo, files) in wanted {
        for (file, bytes) in index.read_files_if_present_in(repo, &files)? {
            out.insert((repo.to_string(), file), bytes);
        }
    }
    Ok(out)
}

/// The plugins of the repositories with features that a build staged
/// (`staged`, lunar's first), as `trust` of build.json records them, each
/// under its own repository, read once when the repositories are staged
/// (before the build runs, so later edits of a tree do not change the
/// record), and a warning for each that cannot be read. For a repository
/// read from a working tree (`--vendor-dir`), what that tree's
/// `vendor.toml` files declare, with the URL of its lunar.toml entry;
/// for one read at its locked commit, the plugins that `lock` (the
/// command's snapshot) locks for it. A plugin that the project's plugins
/// override is left out either way.
pub fn staged_uses(
    project: &Project,
    lock: &Lock,
    staged: &[crate::build::vendor::RepoRecord],
) -> (Vec<TrustUse>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut uses = Vec::new();
    let mut locked = Vec::new();
    for repo in staged {
        match repo.record.path.as_deref() {
            Some(dir) => {
                let Some(entry) = project.config.vendor(&repo.id) else {
                    warnings.push(format!(
                        "the plugins of the working tree of repository {} are not recorded: lunar.toml has no vendor {}",
                        repo.id, repo.id
                    ));
                    continue;
                };
                let (found, found_warnings) = working_tree_uses(project, entry, Path::new(dir));
                uses.extend(found);
                warnings.extend(found_warnings);
            }
            None => locked.push(format!("vendor:{}", repo.id)),
        }
    }
    if locked.is_empty() {
        return (uses, warnings);
    }
    // Only the repositories with features the build staged: the plugins
    // of the vendors without features count only once they act on the
    // build ([`acting_uses`]).
    let mut from_lock: Vec<TrustUse> = crate::config::trust::used(project, lock, "", &[])
        .into_iter()
        .filter(|u| u.kind == "plugin" && locked.contains(&u.from))
        .collect();
    if !from_lock.is_empty() {
        match super::own_plugins(project) {
            Ok(own) => {
                from_lock.retain(|u| !own.iter().any(|p| Some(&p.name) == u.name.as_ref()));
            }
            Err(err) => warnings.push(format!(
                "the project's own plugins cannot be read, so the locked vendor plugins are recorded without the overrides: {err:#}"
            )),
        }
    }
    uses.extend(from_lock);
    (uses, warnings)
}

/// The plugins of the vendors without features that acted on a build, as
/// `trust` of build.json records them: each of `acted` (`(name, from)`:
/// a plugin whose hook ran, or whose key a layer of the profile wrote)
/// that `lock` locks from a vendor without features of lunar.toml, with
/// the permission its row records, and the vendor row of each such vendor
/// that has one. A plugin of one that did not act is no input of the
/// build, and neither is its vendor; the same holds for a build from a
/// vendor working tree, whose vendors without features come from the lock
/// all the same. Their kinds are read at the commits of `lock` (git runs
/// with `tmp`).
pub fn acting_uses(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    acted: &[(String, String)],
) -> Vec<TrustUse> {
    let featureless: Vec<String> = crate::build::vendor_graph::kinds(project, tmp, lock)
        .plugins
        .iter()
        .map(|entry| format!("vendor:{}", entry.id))
        .collect();
    let acting: Vec<&(String, String)> = acted
        .iter()
        .filter(|(name, from)| {
            featureless.contains(from) && lock.plugin(name).is_some_and(|row| &row.from == from)
        })
        .collect();
    if acting.is_empty() {
        return Vec::new();
    }
    crate::config::trust::distinct(
        crate::config::trust::used_rows(project, lock, "", &[])
            .into_iter()
            .filter(|(id, u)| match u.kind {
                "plugin" => acting
                    .iter()
                    .any(|(name, from)| u.name.as_ref() == Some(name) && &u.from == from),
                // The rows of the acting vendors themselves, by ID.
                "vendor" => acting
                    .iter()
                    .any(|(_, from)| *from == format!("vendor:{id}")),
                _ => false,
            })
            .map(|(_, u)| u),
    )
}

/// What `trust` of build.json records for a build of the source
/// `source_id` with `toolchains` before any plugin: the sources it uses
/// ([`crate::config::trust::used`]) without plugins and without the
/// vendor rows that it records only through [`acting_uses`] (kinds read
/// as there).
pub fn build_uses(
    project: &Project,
    tmp: &Path,
    lock: &Lock,
    source_id: &str,
    toolchains: &[crate::config::lock::LockedToolchain],
) -> Vec<TrustUse> {
    // By ID, not URL: another vendor of the same URL that the build uses
    // keeps its row.
    let featureless: Vec<&str> = crate::build::vendor_graph::kinds(project, tmp, lock)
        .plugins
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    crate::config::trust::distinct(
        crate::config::trust::used_rows(project, lock, source_id, toolchains)
            .into_iter()
            .filter(|(id, u)| {
                u.kind != "plugin" && (u.kind != "vendor" || !featureless.contains(&id.as_str()))
            })
            .map(|(_, u)| u),
    )
}

/// The plugins that the `vendor.toml` files (the root's and its members')
/// of the working tree `dir` of the repository with features `entry`
/// declare, as `trust` of build.json records them (with the entry's URL),
/// except those that the project's plugins override; and a warning for
/// each declaration that cannot be read. Both files are read through
/// directories only: a link or a special file is a warning, never
/// followed or opened.
fn working_tree_uses(
    project: &Project,
    entry: &crate::config::VendorEntry,
    dir: &Path,
) -> (Vec<TrustUse>, Vec<String>) {
    let mut warnings = Vec::new();
    let tree = if entry.id == crate::config::LUNAR_VENDOR {
        "the vendor working tree".to_string()
    } else {
        format!("the working tree of repository {}", entry.id)
    };
    let manifest = match super::tree::read_below(dir, Path::new(VENDOR_FILE), TREE_FILE_LIMIT) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), warnings),
        Err(err) => {
            warnings.push(format!(
                "the plugins of {tree} are not recorded: {VENDOR_FILE}: {err}"
            ));
            return (Vec::new(), warnings);
        }
        Ok(bytes) => match parse_vendor_manifest(&bytes) {
            Ok(manifest) => manifest,
            Err(err) => {
                warnings.push(format!("the plugins of {tree} are not recorded: {err:#}"));
                return (Vec::new(), warnings);
            }
        },
    };
    let mut texts = BTreeMap::new();
    for dir_name in &manifest.members {
        let file = member_file(dir_name);
        match super::tree::read_below(dir, Path::new(&file), TREE_FILE_LIMIT) {
            Ok(bytes) => {
                texts.insert(file, bytes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                warnings.push(format!(
                    "the plugins of {tree} are not recorded: {file}: {err}"
                ));
                return (Vec::new(), warnings);
            }
        }
    }
    // Its `requires` may name vendors of another repository with features:
    // the index resolves them, and they do not change which plugins it
    // declares.
    let VendorSet {
        vendors, problems, ..
    } = vendors_of(Some(&manifest), &texts, &[]);
    if !problems.is_empty() {
        warnings.push(format!(
            "the plugins of {tree} are not recorded: {}",
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ));
        return (Vec::new(), warnings);
    }
    let dirs = plugin_dirs(&vendors);
    if dirs.is_empty() {
        return (Vec::new(), warnings);
    }
    let own = super::own_plugins(project).unwrap_or_else(|err| {
        warnings.push(format!(
            "the project's own plugins cannot be read, so the plugins of {tree} are recorded without the overrides: {err:#}"
        ));
        Vec::new()
    });
    let mut uses = Vec::new();
    for (_, path) in dirs {
        let dir_name = path.rsplit('/').next().unwrap_or(path);
        if own.iter().any(|p| p.name == dir_name) {
            continue;
        }
        let relative = Path::new(path).join(MANIFEST_FILE);
        let read = super::tree::read_below(dir, &relative, TREE_FILE_LIMIT)
            .map_err(|err| anyhow::anyhow!("{}: {err}", relative.display()))
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| anyhow::anyhow!("{} is not UTF-8", relative.display()))
            })
            .and_then(|text| check_named(&dir.join(path), dir_name, &text));
        match read {
            Ok(manifest) => uses.push(TrustUse {
                kind: "plugin",
                url: entry.url.clone(),
                from: format!("vendor:{}", entry.id),
                name: Some(manifest.name),
                permission: Some(manifest.permission),
            }),
            Err(err) => warnings.push(format!("plugin {path} of {tree} is not recorded: {err:#}")),
        }
    }
    (uses, warnings)
}

/// The lock entries of `declared` (of every vendor), one per name. Two
/// declarations of one name with other directories or commits are
/// `trust.conflict`, which lists each declarer.
pub fn lock_entries(declared: &[Declared]) -> Result<Vec<LockedPlugin>, ConfigError> {
    let mut by_name: BTreeMap<&str, Vec<&Declared>> = BTreeMap::new();
    for plugin in declared {
        by_name
            .entry(plugin.manifest.name.as_str())
            .or_default()
            .push(plugin);
    }
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    let mut first_conflict = None;
    for (name, mut list) in by_name {
        list.sort_by(|a, b| (&a.from, &a.path).cmp(&(&b.from, &b.path)));
        let first = list[0];
        // Two vendors of one repository (the root and a member) may
        // declare one directory of one commit; two vendors of lunar.toml
        // never share a plugin, even at one commit.
        if list
            .iter()
            .any(|d| d.from != first.from || d.path != first.path || d.commit != first.commit)
        {
            first_conflict.get_or_insert(name.to_string());
            problems.push(format!(
                "plugin {name} is declared more than once: {}",
                list.iter()
                    .map(|d| format!("{} at {} (commit {})", d.from, d.path, short(&d.commit)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            continue;
        }
        entries.push(first.locked());
    }
    match first_conflict {
        None => Ok(entries),
        Some(name) => Err(ConfigError::many(problems)
            .with_at(location(VENDOR_FILE, None, Some(&format!("plugins {name}"))))
            .with_code("trust.conflict")
            .with_why(
                "each plugin name comes from one directory at one commit; lunar does not pick one of two declarations",
            )
            .with_hint(
                "rename one of the plugins, or have one vendor stop declaring it, then lock the vendor again",
            )
            .with_next("lunar vendor lock")),
    }
}

/// A directory of extracted vendor plugins, removed when dropped.
#[derive(Debug)]
pub struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// The plugins of the project's vendors, each extracted from its locked
/// commit, and why each one may not run (`None` when lunar.lock locks it
/// as vendor.toml declares it).
#[derive(Debug, Default)]
pub struct VendorPlugins {
    pub plugins: Vec<(Plugin, Option<String>)>,
    /// The declared plugins that `own` overrides, which are not extracted.
    pub shadowed: Vec<Shadowed>,
    /// The declared plugins that cannot be extracted from the locked
    /// commit (a symbolic link in the directory, say), each with why. They
    /// are left out, so that one broken plugin does not stop the others.
    pub broken: Vec<Broken>,
    /// Where the plugins were extracted; removed with this value.
    pub scratch: Option<Scratch>,
}

/// Why `declared` may not run as `lock` has it: unlocked, or locked
/// otherwise; `None` when the lock has it as declared.
fn lock_problem(lock: &Lock, declared: &Declared) -> Option<String> {
    let wanted = declared.locked();
    match lock.plugin(&wanted.name) {
        None => Some(format!("{LOCK_FILE} does not lock it")),
        Some(locked) if locked.same_lock(&wanted) => None,
        Some(locked) if locked.same_source(&wanted) => Some(format!(
            "{LOCK_FILE} locks it with {}, but its plugin.toml at the locked commit declares {}; run `lunar vendor lock` and review the change",
            locked.describe_stages(),
            wanted.describe_stages()
        )),
        Some(locked) => Some(format!(
            "{LOCK_FILE} locks it from {} at {} (commit {}) with permission {}, but {VENDOR_FILE} declares {} with permission {}",
            locked.from,
            locked.path,
            short(&locked.commit),
            locked.permission,
            wanted.path,
            wanted.permission
        )),
    }
}

/// The plugins that the project's vendor declares at its commit of
/// `lock`, extracted below the home's temporary directory, except those
/// that `own` (the project's plugins) overrides, which are
/// left out before the conflict check. A vendor that is not locked brings
/// none. A vendor whose locked commit cannot be read (no local clone, the
/// commit missing from it) brings none either, unless the lock has plugins
/// of it: then the error says why it cannot be read.
pub fn discover(
    project: &Project,
    home: &Home,
    lock: &Lock,
    own: &[Plugin],
) -> Result<VendorPlugins> {
    discover_with(project, home, lock, own, false, &[])
}

/// [`discover`] without the plugins of the repositories with features
/// `trees` (lunar.toml entry IDs): a build reads the plugins of a
/// repository given as a working tree (`--vendor-dir`) in place, those of
/// the other repositories with features and of the vendors without
/// features from the lock.
pub fn discover_without(
    project: &Project,
    home: &Home,
    lock: &Lock,
    own: &[Plugin],
    trees: &[&str],
) -> Result<VendorPlugins> {
    discover_with(project, home, lock, own, false, trees)
}

/// Discovers vendor plugins for command lookup, reporting unreadable locked plugins as broken.
pub fn discover_for_command(
    project: &Project,
    home: &Home,
    lock: &Lock,
    own: &[Plugin],
) -> Result<VendorPlugins> {
    discover_with(project, home, lock, own, true, &[])
}

fn discover_with(
    project: &Project,
    home: &Home,
    lock: &Lock,
    own: &[Plugin],
    command: bool,
    trees: &[&str],
) -> Result<VendorPlugins> {
    unlocked_plugin_vendors(project, home, lock)?;
    // Project plugins come first (the caller's), then `lunar`, then the
    // other repositories with features in the order lunar.toml writes
    // them, then each vendor without features in ID order. Plugin names
    // are unique across all of them ([`lock_entries`]).
    let mut found: Vec<(&VendorEntry, LockedCommit, Vec<Declared>)> = Vec::new();
    let mut out = VendorPlugins::default();
    let kinds = crate::build::vendor_graph::kinds(project, &home.tmp_dir()?, lock);
    let mut features: Vec<&VendorEntry> = kinds.features.clone();
    features.sort_by_key(|entry| project.config.written_rank(&entry.id));
    // The vendors of each repository with features read here, for the
    // `requires` of lunar's.
    let mut feature_vendors: Vec<(&str, Vec<IndexedVendor>)> = Vec::new();
    let mut lunar_read = false;
    for entry in features.iter().chain(kinds.plugins.iter()).copied() {
        let from = format!("vendor:{}", entry.id);
        let with_features = features.iter().any(|f| f.id == entry.id);
        if lock.vendor(&entry.id).is_none() || (with_features && trees.contains(&entry.id.as_str()))
        {
            continue;
        }
        let locked = match locked_commit_of(project, home, lock, entry) {
            Ok(locked) => locked,
            Err(error) if command => {
                out.broken.extend(
                    lock.plugins
                        .iter()
                        .filter(|plugin| plugin.from == from)
                        .map(|plugin| Broken {
                            name: plugin.name.clone(),
                            from: plugin.from.clone(),
                            path: plugin.path.clone(),
                            reason: format!("{error:#}"),
                            kind: BrokenKind::NotExtracted,
                        }),
                );
                continue;
            }
            Err(err) if lock.plugins.iter().any(|p| p.from == from) => return Err(err),
            Err(_) => continue,
        };
        // A vendor without features is always read at its locked commit:
        // it has no working tree mode.
        let Declarations {
            plugins: declared,
            shadowed,
            indexed,
            ..
        } = if with_features {
            declared(&locked.tmp, &locked.repo, &entry.id, &locked.commit, || {
                Ok(own.to_vec())
            })?
        } else {
            declared_without_features(&locked.tmp, &locked.repo, &entry.id, &locked.commit, || {
                Ok(own.to_vec())
            })?
        };
        if with_features {
            lunar_read |= entry.id == crate::config::LUNAR_VENDOR;
            feature_vendors.push((&entry.id, indexed));
        }
        out.shadowed.extend(shadowed);
        found.push((entry, locked, declared));
    }
    // lunar's plugins run only once the `requires` of its vendors resolve,
    // across every repository with features of the lock: one given as a
    // working tree is read at its locked commit for that.
    if lunar_read {
        let mut vendors = Vec::new();
        for entry in &features {
            match feature_vendors.iter().find(|(id, _)| *id == entry.id) {
                Some((_, indexed)) => vendors.extend(indexed.iter().cloned()),
                None => {
                    let locked = locked_commit_of(project, home, lock, entry)?;
                    let declarations =
                        declared(&locked.tmp, &locked.repo, &entry.id, &locked.commit, || {
                            Ok(Vec::new())
                        })?;
                    vendors.extend(declarations.indexed);
                }
            }
        }
        let problems = crate::build::vendor_manifest::resolve(&vendors).problems;
        if !problems.is_empty() {
            return Err(vendor_error(problems));
        }
    }
    let all: Vec<Declared> = found.iter().flat_map(|f| f.2.iter().cloned()).collect();
    lock_entries(&all)?;
    if all.is_empty() {
        return Ok(out);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = home
        .tmp_dir()?
        .join(format!("plugins-{}-{stamp}", std::process::id()));
    let scratch = Scratch(dir.clone());
    // One plugin at a time: one that cannot be extracted is left out and
    // reported, and the others stay usable.
    let mut count = 0;
    for (entry, locked, declared) in &found {
        for d in declared {
            // <scratch>/<n>/<vendor id>/<path>: a directory of its own each.
            let one = dir.join(count.to_string()).join(&entry.id);
            count += 1;
            fs::create_dir_all(&one).with_context(|| format!("cannot create {}", one.display()))?;
            if let Err(err) = archive(
                &locked.tmp,
                &locked.repo,
                &locked.commit,
                std::slice::from_ref(&d.path),
                &one,
            ) {
                remove_tree(&one)?;
                out.broken.push(Broken {
                    name: d.manifest.name.clone(),
                    from: d.from.clone(),
                    path: d.path.clone(),
                    reason: format!("{err:#}"),
                    kind: BrokenKind::NotExtracted,
                });
                continue;
            }
            // The locked tree's own entries too: the export can leave some
            // out (`export-ignore`).
            let in_tree = match d.manifest.entry.cargo {
                Some(_) => {
                    locked_cargo_entries(&locked.tmp, &locked.repo, &locked.commit, d)?.problems
                }
                None => Vec::new(),
            };
            cargo_inputs_checked(d, &one.join(&d.path), &in_tree)?;
            let plugin = Plugin {
                name: d.manifest.name.clone(),
                dir: one.join(&d.path),
                manifest: d.manifest.clone(),
                manifest_text: d.text.clone(),
                origin: d.origin(&entry.url),
                extracted: Some(one.clone()),
            };
            out.plugins.push((plugin, lock_problem(lock, d)));
        }
    }
    out.scratch = Some(scratch);
    Ok(out)
}

/// `vendor.not_locked` for the first vendor without features of lunar.toml
/// that lunar.lock does not lock but whose local `main` declares plugins:
/// a command that uses the lock does not leave them out silently.
fn unlocked_plugin_vendors(project: &Project, home: &Home, lock: &Lock) -> Result<()> {
    for entry in crate::build::vendor_graph::kinds(project, &home.tmp_dir()?, lock).plugins {
        if lock.vendor(&entry.id).is_none() && declares_plugins_unlocked(project, home, entry) {
            locked_single(project, lock, entry)?;
        }
    }
    Ok(())
}

/// Whether the vendor without features `entry`, which lunar.lock does not
/// lock, declares plugins at the `main` of its local clone: then a command
/// that uses the lock stops with `vendor.not_locked` rather than leave
/// them out. A clone that is missing or cannot be read declares none.
fn declares_plugins_unlocked(project: &Project, home: &Home, entry: &VendorEntry) -> bool {
    let local = crate::build::vendor::entry_dir(project, entry);
    if !local.join(".git").exists() {
        return false;
    }
    let Ok(tmp) = home.tmp_dir() else {
        return false;
    };
    git::locked_output(
        &tmp,
        &local,
        &[
            "show",
            &format!(
                "refs/heads/{}:{VENDOR_FILE}",
                crate::build::vendor::VENDOR_BRANCH
            ),
        ],
    )
    .ok()
    .and_then(|bytes| {
        crate::build::vendor_manifest::VendorManifest::parse(&String::from_utf8_lossy(&bytes)).ok()
    })
    .is_some_and(|manifest| !manifest.plugins.is_empty())
}

/// One vendor plugin with a `cargo` entry whose Cargo dependencies
/// `lunar plugin fetch` fetched.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FetchedPlugin {
    pub name: String,
    /// `vendor:<id>`.
    pub from: String,
    /// The plugin directory in the vendor repository.
    pub path: String,
    pub commit: String,
    /// How the dependencies were fetched: `network` (in the network
    /// sandbox) or `host`; `None` when the plugin failed before.
    pub cargo: Option<super::Permission>,
    /// Why the dependencies could not be fetched; the others go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<FetchError>,
}

/// The error of one plugin of `lunar plugin fetch`, with the code, hint
/// and next command that a failed command reports.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FetchError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub next: Vec<String>,
}

impl FetchError {
    pub(crate) fn new(err: &anyhow::Error) -> Self {
        let report = crate::infra::error::error_report(err);
        Self {
            code: report.code,
            message: format!("{err:#}"),
            hint: report.hint,
            next: report.next,
        }
    }
}

/// Fetches the Cargo dependencies of every vendor plugin with a `cargo`
/// entry at the vendor's locked commit ([`super::cargo::fetch_vendor`]):
/// on the host for a plugin of `lunar` with permission host and for
/// every Rust plugin of a vendor without features that has one
/// ([`host_fetching_vendors`]), else in the network sandbox. A plugin
/// that lunar.lock does not lock as declared is recorded with its error
/// and not fetched, and so is one that cannot be extracted from the
/// locked commit; the others go on.
/// `helper` is lunar itself, for the sandbox probe. The project's plugins
/// (`own`) are read only when the lock has a vendor plugin.
pub fn fetch(
    project: &Project,
    home: &Home,
    lock: &Lock,
    own: &dyn Fn() -> Result<Vec<Plugin>>,
    helper: &Path,
) -> Result<Vec<FetchedPlugin>> {
    // An unlocked vendor without features is the error, before any
    // project plugin is read.
    unlocked_plugin_vendors(project, home, lock)?;
    if !lock.plugins.iter().any(|p| p.from.starts_with("vendor:")) {
        return Ok(Vec::new());
    }
    let found = discover(project, home, lock, &own()?)?;
    let host_vendors = host_fetching_vendors(&found);
    let mut fetched = Vec::new();
    for (plugin, problem) in &found.plugins {
        if plugin.manifest.entry.cargo.is_none() {
            continue;
        }
        let Origin::Vendor { path, commit, .. } = &plugin.origin else {
            continue;
        };
        let mut report = FetchedPlugin {
            name: plugin.name.clone(),
            from: plugin.origin.label(),
            path: path.clone(),
            commit: commit.clone(),
            cargo: None,
            error: None,
        };
        let result = match problem {
            Some(problem) => Err(not_locked(plugin, problem).into()),
            None => {
                let on_host = match &plugin.origin {
                    Origin::Vendor { id, .. } if id != crate::config::LUNAR_VENDOR => {
                        host_vendors.contains(id.as_str())
                    }
                    _ => plugin.manifest.permission == super::Permission::Host,
                };
                let isolation = if on_host {
                    Ok(super::cargo::FetchIsolation::Host)
                } else {
                    super::sandbox::available(helper, true)
                        .map(super::cargo::FetchIsolation::Sandbox)
                        .map_err(|found| {
                            super::sandbox::unavailable(
                                &plugin.name,
                                "network (the fetch of its Cargo dependencies)",
                                &found,
                                false,
                            )
                        })
                };
                isolation.and_then(|isolation| {
                    super::cargo::fetch_vendor(home, plugin, &isolation)?;
                    Ok(isolation)
                })
            }
        };
        match result {
            Ok(isolation) => {
                report.cargo = Some(match isolation {
                    super::cargo::FetchIsolation::Host => super::Permission::Host,
                    super::cargo::FetchIsolation::Sandbox(_) => super::Permission::Network,
                });
            }
            Err(err) => report.error = Some(FetchError::new(&err)),
        }
        fetched.push(report);
    }
    for broken in &found.broken {
        fetched.push(FetchedPlugin {
            name: broken.name.clone(),
            from: broken.from.clone(),
            path: broken.path.clone(),
            commit: lock
                .plugin(&broken.name)
                .map(|p| p.commit.clone())
                .unwrap_or_default(),
            cargo: None,
            error: Some(FetchError::new(&broken.error().into())),
        });
    }
    fetched.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(fetched)
}

/// What `lunar plugin fetch --vendor-dir <dir>` fetches: the Cargo
/// dependencies of the Rust plugins with hooks that the vendor working
/// tree `dir` declares, read in place as a build from it reads them, by
/// its own Cargo.lock: on the host for permission host, else in the
/// network sandbox. A plugin above the level that trust.toml gives the
/// vendor's repository is not fetched (`plugin.not_locked`), as a build
/// would not run it. The locked plugins of the vendors without features
/// are left to `lunar plugin fetch` without the option.
pub fn fetch_working_tree(
    project: &Project,
    home: &Home,
    dir: &Path,
    helper: &Path,
) -> Result<Vec<FetchedPlugin>> {
    let root = crate::build::vendor::tree_to_read(project, Some(dir))?;
    let index = crate::build::index::VendorIndex::from_dir(&root)?;
    fetch_in_place(project, home, &index, helper)
}

/// [`fetch_working_tree`] of the working trees of `input`
/// (`--vendor-dir`, repeatable): the Rust plugins with hooks that each
/// declares, read in place as a build from them reads them. A project with
/// lunar's repository alone and its tree is [`fetch_working_tree`].
pub fn fetch_working_trees(
    project: &Project,
    home: &Home,
    input: &crate::build::vendor::VendorInput,
    helper: &Path,
) -> Result<Vec<FetchedPlugin>> {
    if let Some(dir) = input.lunar()
        && input.trees().count() == 1
        && !crate::build::vendor::has_other_repositories(project)
    {
        return fetch_working_tree(project, home, dir, helper);
    }
    let index = crate::build::vendor::index(project, home, input)?;
    fetch_in_place(project, home, &index, helper)
}

/// The fetch of the Rust plugins with hooks of `index` that are read in
/// place (from a working tree).
fn fetch_in_place(
    project: &Project,
    home: &Home,
    index: &crate::build::index::VendorIndex,
    helper: &Path,
) -> Result<Vec<FetchedPlugin>> {
    let found = super::hook::HookPlugins::load(project, home, index)?;
    if let Some(err) = found.unusable() {
        return Err(err);
    }
    let mut fetched = Vec::new();
    for hooked in &found.plugins {
        let plugin = &hooked.plugin;
        let Origin::Vendor { path, commit, .. } = &plugin.origin else {
            continue;
        };
        if plugin.manifest.entry.cargo.is_none() || !commit.is_empty() {
            continue;
        }
        let result = match &hooked.problem {
            Some(problem) => Err(not_locked(plugin, problem).into()),
            None => {
                let isolation = if plugin.manifest.permission == super::Permission::Host {
                    Ok(super::cargo::FetchIsolation::Host)
                } else {
                    super::sandbox::available(helper, true)
                        .map(super::cargo::FetchIsolation::Sandbox)
                        .map_err(|found| {
                            super::sandbox::unavailable(
                                &plugin.name,
                                "network (the fetch of its Cargo dependencies)",
                                &found,
                                false,
                            )
                        })
                };
                isolation.and_then(|isolation| {
                    super::cargo::fetch_vendor(home, plugin, &isolation)?;
                    Ok(isolation)
                })
            }
        };
        fetched.push(FetchedPlugin {
            name: plugin.name.clone(),
            from: plugin.origin.label(),
            path: path.clone(),
            commit: String::new(),
            cargo: result.as_ref().ok().map(|isolation| match isolation {
                super::cargo::FetchIsolation::Host => super::Permission::Host,
                super::cargo::FetchIsolation::Sandbox(_) => super::Permission::Network,
            }),
            error: result.err().map(|err| FetchError::new(&err)),
        });
    }
    fetched.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(fetched)
}

/// The vendors without features whose Rust plugins `lunar plugin fetch`
/// fetches on the host: those with a plugin of permission host and a
/// `cargo` entry among `found`, which holds only the plugins that the
/// project does not override, and that lunar.lock locks as declared.
/// Their other Rust plugins share the host fetch (and the user's
/// credentials for private dependencies); a vendor whose host Rust
/// plugins are all overridden or unlocked fetches in the network sandbox.
/// An `exec` or `bin` host plugin does not count, and the plugins of
/// `lunar` fetch by their own permission.
fn host_fetching_vendors(found: &VendorPlugins) -> std::collections::BTreeSet<&str> {
    found
        .plugins
        .iter()
        .filter(|(plugin, problem)| {
            problem.is_none()
                && plugin.manifest.entry.cargo.is_some()
                && plugin.manifest.permission == super::Permission::Host
        })
        .filter_map(|(plugin, _)| match &plugin.origin {
            Origin::Vendor { id, .. } if id != crate::config::LUNAR_VENDOR => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

/// The `plugin.not_locked` error for the vendor plugin `plugin` that may
/// not run because of `problem`.
pub fn not_locked(plugin: &Plugin, problem: &str) -> ConfigError {
    if let Origin::Vendor {
        id, url, commit, ..
    } = &plugin.origin
        && commit.is_empty()
    {
        return working_tree_not_locked(
            &plugin.name,
            id,
            url,
            plugin.manifest.permission.level(),
            problem,
        );
    }
    ConfigError::new(format!(
        "plugin {} of {} does not run: {problem}",
        plugin.name,
        plugin.origin.label()
    ))
    .with_at(location(LOCK_FILE, None, Some(&format!("plugin {}", plugin.name))))
    .with_code("plugin.not_locked")
    .with_why(
        "a vendor's plugin runs only as lunar.lock records it: from the locked vendor commit, with the permission that trust.toml allows",
    )
    .with_hint("lock the vendor again, which locks the plugins its vendor.toml declares, and confirm the change")
    .with_next("lunar vendor lock")
}

fn working_tree_not_locked(
    name: &str,
    id: &str,
    url: &str,
    level: PluginLevel,
    problem: &str,
) -> ConfigError {
    let normalized = crate::config::trust::normalize(url).unwrap_or_else(|_| url.to_string());
    ConfigError::new(format!(
        "plugin {name} of vendor:{id} (vendor working tree) does not run: {problem}"
    ))
    .with_at(location(
        crate::config::trust::TRUST_FILE,
        None,
        Some(&crate::config::trust::display_url(&normalized)),
    ))
    .with_code("plugin.not_locked")
    .with_why(
        "lunar.lock does not lock the plugins of a vendor working tree (--vendor-dir), so each runs only up to the plugins level that trust.toml gives the vendor's repository, and only from directories without links",
    )
    .with_hint(format!(
        "if you trust the vendor's working tree, allow its plugins with `{}`, and keep links out of the plugin's path",
        crate::config::trust::add_command(&normalized, Some(level))
    ))
    .with_next("lunar trust list")
}

/// The `plugin.not_extracted` error for a vendor plugin that `plugin show`
/// or `plugin run` names but that cannot be extracted from the locked
/// commit: it carries the cause, which the list only notes.
pub fn not_extracted(broken: &Broken) -> ConfigError {
    ConfigError::new(format!(
        "plugin {} of {} ({}) cannot be extracted from the locked commit: {}",
        broken.name, broken.from, broken.path, broken.reason
    ))
    .with_at(location(
        LOCK_FILE,
        None,
        Some(&format!("plugin {}", broken.name)),
    ))
    .with_code("plugin.not_extracted")
    .with_why(
        "a vendor's plugin runs only as extracted from the locked vendor commit, and git could not extract its directory (a symbolic link in it, say)",
    )
    .with_hint("fix the plugin directory in the vendor repository, then lock the vendor at a commit that has the fix")
    .with_next("lunar vendor lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::Permission;

    fn declared(vendor: &str, path: &str, commit: &str) -> Declared {
        let name = path.rsplit('/').next().unwrap();
        let text = format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1\"\npermission = \"network\"\n\n[entry]\nexec = [\"run.sh\"]\n"
        );
        Declared {
            from: format!("vendor:{vendor}"),
            vendor: vendor.to_string(),
            path: path.to_string(),
            commit: commit.to_string(),
            manifest: crate::plugin::discover::check(Path::new(path), &text).unwrap(),
            text,
        }
    }

    const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";
    const B: &str = "4649614b4030ad825f2e94401d04526651f44e88";

    #[test]
    fn plugin_paths_stay_inside_the_vendor_repository() {
        for good in ["tools/zram-tune", "x", "a.b/c_d-e"] {
            assert!(valid_path(good), "{good}");
        }
        for bad in [
            "", "/abs", "a//b", "a/", "./a", "a/../b", "..", ".git/x", "a b", "a\\b", "ü",
        ] {
            assert!(!valid_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn each_declared_plugin_is_locked_with_its_commit_and_permission() {
        let entries = lock_entries(&[
            declared("lunar", "tools/b", A),
            declared("lunar", "tools/a", A),
        ])
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a");
        assert_eq!(entries[0].from, "vendor:lunar");
        assert_eq!(entries[0].path, "tools/a");
        assert_eq!(entries[0].commit, A);
        assert_eq!(entries[0].permission, Permission::Network);
    }

    #[test]
    fn one_name_from_two_places_is_a_conflict_that_lists_each_declarer() {
        for (one, two) in [
            (declared("lunar", "a/x", A), declared("lunar", "b/x", A)),
            (declared("lunar", "a/x", A), declared("other", "a/x", B)),
        ] {
            let err = lock_entries(&[one.clone(), two.clone()]).unwrap_err();
            assert_eq!(err.details.code, Some("trust.conflict"));
            let message = err.to_string();
            for d in [&one, &two] {
                let listed = format!("{} at {} (commit {})", d.from, d.path, &d.commit[..7]);
                assert!(message.contains(&listed), "{message}");
            }
        }
        // Two vendors of lunar.toml never share a plugin, even one
        // directory of one commit (a fork and a mirror at one commit).
        let one = declared("extras-a", "tools/x", A);
        let two = declared("extras-b", "tools/x", A);
        let err = lock_entries(&[one, two]).unwrap_err();
        assert_eq!(err.details.code, Some("trust.conflict"));
        assert_eq!(err.details.next, ["lunar vendor lock"]);
        // The same declaration twice is one plugin.
        let same = declared("lunar", "a/x", A);
        assert_eq!(lock_entries(&[same.clone(), same]).unwrap().len(), 1);
    }

    #[test]
    fn a_plugin_runs_only_when_the_lock_records_it_as_declared() {
        let plugin = declared("lunar", "tools/probe", A);
        let mut lock = Lock::default();
        assert_eq!(
            lock_problem(&lock, &plugin).as_deref(),
            Some("lunar.lock does not lock it")
        );
        lock.plugins = vec![plugin.locked()];
        assert_eq!(lock_problem(&lock, &plugin), None);
        // The scope of a lock row is checked on its own: a row with one
        // still locks the plugin.
        lock.plugins[0].scope = vec!["lunar-xiaomi".to_string()];
        assert_eq!(lock_problem(&lock, &plugin), None);
        // A lock entry edited by hand to a lower permission than the
        // manifest asks for would pass the trust check with less than the
        // plugin then does: it is not the plugin's lock entry.
        let changes: [fn(&mut LockedPlugin); 3] = [
            |p| p.permission = Permission::Sandbox,
            |p| p.commit = B.to_string(),
            |p| p.path = "other/probe".to_string(),
        ];
        for change in changes {
            let mut entry = plugin.locked();
            change(&mut entry);
            lock.plugins = vec![entry];
            let problem = lock_problem(&lock, &plugin).unwrap();
            assert!(problem.contains("but vendor.toml declares"), "{problem}");
        }
    }

    #[test]
    fn a_lock_row_pins_the_hooks_and_gates_of_plugin_toml() {
        let text = "name = \"lunar-rust\"\nschema = 1\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.py\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", codes = [\"E-RUST\"], units = \"feature\" },\n  { id = \"macro-style\", codes = [], units = \"feature\" },\n]\n".to_string();
        let plugin = Declared {
            manifest: crate::plugin::discover::check(Path::new("plugins/lunar-rust"), &text)
                .unwrap(),
            text,
            ..declared("lunar", "plugins/lunar-rust", A)
        };
        let row = plugin.locked();
        assert_eq!(row.hooks, [lunar_plugin_api::Stage::Scan]);
        let gates = row.gates.clone().unwrap();
        assert_eq!(gates.of(lunar_plugin_api::Stage::Scan).len(), 2);
        let mut lock = Lock {
            plugins: vec![row.clone()],
            ..Lock::default()
        };
        assert_eq!(lock_problem(&lock, &plugin), None);
        // A row written by a lunar that did not pin them, a gate removed,
        // a code added: each is not the plugin's lock row.
        let changes: [fn(&mut LockedPlugin); 4] = [
            |p| p.hooks.clear(),
            |p| p.gates = None,
            |p| {
                p.gates.as_mut().unwrap().scan.as_mut().unwrap().pop();
            },
            |p| {
                p.gates.as_mut().unwrap().scan.as_mut().unwrap()[1]
                    .codes
                    .push("E-RUST".to_string())
            },
        ];
        for change in changes {
            let mut entry = row.clone();
            change(&mut entry);
            lock.plugins = vec![entry];
            let problem = lock_problem(&lock, &plugin).unwrap();
            assert!(
                problem.contains("lunar.lock locks it with hooks [")
                    && problem.contains("but its plugin.toml at the locked commit declares hooks [scan] and gates {scan: unsafe (feature) [E-RUST], macro-style (feature) []}"),
                "{problem}"
            );
        }
        // A plugin without hooks and gates writes neither.
        let plain = declared("lunar", "tools/probe", A).locked();
        assert!(plain.hooks.is_empty() && plain.gates.is_none());
        let lock = Lock {
            plugins: vec![row],
            ..Lock::default()
        };
        let text = lock.to_toml().unwrap();
        assert!(
            text.contains("    hooks = [\n      \"scan\",\n    ],\n")
                && text.contains("    gates = {\n      scan = [\n        {\n          codes = [\n            \"E-RUST\",\n          ],\n          id = \"unsafe\",\n          units = \"feature\",\n        },\n"),
            "{text}"
        );
        assert_eq!(toml::from_str::<Lock>(&text).unwrap().plugins, lock.plugins);
    }
}
