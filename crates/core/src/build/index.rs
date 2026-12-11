// SPDX-License-Identifier: Apache-2.0
//! The index of a vendor repository: every feature, its ID, the raw text of
//! its definition files, the list of its files, and the alias table.
//!
//! A build indexes the whole repository first, resolves the profile's
//! feature names (IDs or aliases) against the index, and only then exports
//! the resolved IDs. The index reads text only; it never exports sources.
//!
//! A feature is a directory holding `manifest.toml`; its ID is the
//! directory's path relative to the repository root. The manifest may list
//! `aliases`, the old names a profile may still use for the feature.
//! Problems found while indexing are recorded in [`VendorIndex::problems`]
//! instead of failing the index, so one broken feature does not stop builds
//! that do not select it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::build::capability::Capability;
use crate::build::facts::FactState;
use crate::build::feature::MANIFEST_FILE;
use crate::build::manifest::manifest::Provides;
use crate::build::modgroup::GROUP_FILE;
use crate::build::problem::{Problem, codes, column_of, line_of};
use crate::build::vendor_manifest::{
    AbsentVendor, IndexedVendor, PluginVendorDep, Resolution, VENDOR_FILE, VendorManifest,
    VendorSet, Visibility, VisibilitySource, is_skipped, member_file, vendors_of,
};
use crate::config::{LUNAR_VENDOR, MAX_FEATURE_ID_DEPTH, is_feature_id};
use crate::infra::error::ConfigError;
use crate::infra::git;

/// The option definitions of a v2 feature.
pub const CONFIG_FILE: &str = "config.toml";
/// The build description of a v2 feature.
pub const BUILD_FILE: &str = "build.toml";
/// The feature README that supplies Kconfig help.
pub const README_FILE: &str = "README.md";
/// The optional title and description of an intermediate directory.
pub const SUBSYSTEM_FILE: &str = "subsystem.toml";
/// Headers shared between features, exported with every build that has
/// features.
pub const INCLUDE_DIR: &str = "include";
/// The files of a v2 feature whose text the index keeps.
pub const V2_FILES: &[&str] = &[MANIFEST_FILE, CONFIG_FILE, BUILD_FILE, README_FILE];

/// Decode feature definitions in both the index and directory parser.
pub(crate) fn definition_text(
    path: &str,
    bytes: Vec<u8>,
) -> Result<String, std::string::FromUtf8Error> {
    if path.rsplit('/').next() == Some(README_FILE) {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        String::from_utf8(bytes)
    }
}

/// Reads the listed repository paths, returning their bytes by path.
type ReadFiles<'a> = dyn FnMut(&[String]) -> Result<BTreeMap<String, Vec<u8>>> + 'a;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFeature {
    pub id: String,
    /// The raw text of the feature's definition files that exist, by file
    /// name: `manifest.toml`, `config.toml`, `build.toml`.
    pub texts: BTreeMap<String, String>,
    /// Every file below the feature directory, relative to it, sorted.
    pub paths: Vec<String>,
    /// The aliases from `manifest.toml`.
    pub aliases: Vec<String>,
    /// The `visibility` of the feature's `manifest.toml`; `None` when it
    /// has none (or it does not parse, which the manifest check reports).
    pub visibility: Option<Visibility>,
    /// The source facts of the feature, or why they are not read yet
    /// ([`IndexedFeature::facts`]).
    pub facts: FactState,
}

impl IndexedFeature {
    /// The path of `file` relative to the repository root.
    pub fn file(&self, file: &str) -> String {
        format!("{}/{file}", self.id)
    }
}

#[derive(Debug, Clone, Default)]
pub struct VendorIndex {
    pub features: BTreeMap<String, IndexedFeature>,
    /// The text of every `subsystem.toml` in an intermediate directory, by
    /// directory (relative to the repository root).
    pub subsystems: BTreeMap<String, String>,
    /// Alias to the IDs that list it, sorted by ID. One alias may stand for
    /// several features (a feature split in several).
    pub aliases: BTreeMap<String, Vec<String>>,
    /// Vendor module groups: directory -> (text of `group.toml`, the files
    /// of the directory relative to it).
    pub groups: BTreeMap<String, IndexedGroup>,
    /// Whether the repository has a top-level `include/` directory; for
    /// several repositories, whether the main one has.
    pub has_include: bool,
    /// The directories of the vendors (`""` for the root vendor) that hold
    /// an `allow/` directory with files.
    pub allow_dirs: Vec<String>,
    /// The repository's `vendor.toml`; `None` when it has none.
    pub vendor: Option<VendorManifest>,
    /// The root vendor and its members, root first; empty without
    /// `vendor.toml`.
    pub vendors: Vec<IndexedVendor>,
    pub absent: Vec<AbsentVendor>,
    /// The `requires` entries with `features = false` of the vendors: only
    /// recorded here, as they name vendors of other repositories, which
    /// the project checks. The index never depends on them.
    pub plugin_vendor_deps: Vec<PluginVendorDep>,
    /// The vendors without features of the project, each read at the commit
    /// lunar.lock locks, once the project's vendor graph is checked
    /// ([`crate::build::vendor_graph::attach`]); empty for an index built
    /// without a project. They add no feature, absent vendor or data
    /// directory to the index: only the scope and `requires` of their
    /// plugins read them.
    pub featureless: Vec<crate::build::vendor_graph::FeaturelessVendor>,
    /// All providers, including duplicates so lookups cannot silently choose one.
    pub providers: BTreeMap<Capability, Vec<String>>,
    /// The data directories of the vendors' plugins: for each plugin with
    /// `data`, each name at the root of each vendor of its scope. The
    /// index holds no feature there.
    pub data_dirs: Vec<DataDir>,
    /// Every plugin that a vendor of the index declares in vendor.toml
    /// `plugins`, with the bytes of its plugin.toml as the index read them:
    /// the one snapshot that the bindings, the embed lookup and the build's
    /// hooks go by ([`crate::build::binding`]).
    pub plugins: Vec<IndexedPlugin>,
    /// The plugin each feature names (`plugin` of its manifest.toml), by
    /// feature ID; a wrong one too, which `E-PLUGIN-REF` reports.
    pub bindings: BTreeMap<String, String>,
    /// The Rust runtime of the index ([`crate::build::rust_runtime::of`]),
    /// read once when the index is built: `None` without a provider, and
    /// when its declaration cannot be read or breaks the rules, which the
    /// callers of [`crate::build::rust_runtime::of`] report.
    pub runtime: Option<crate::build::rust_runtime::Runtime>,
    pub problems: Vec<Problem>,
    /// The repositories the index holds, each with where its files live,
    /// for reading more of them later: the main part (lunar's, root
    /// namespace `""`) first; empty for an index built in memory.
    parts: Vec<RepoPart>,
    /// The lock of the project that checked the index's vendor graph
    /// ([`crate::build::vendor_graph::attach`]); `None` for an index that
    /// no project checked.
    context: Option<std::sync::Arc<LockContext>>,
}

/// The lock of the project an index belongs to, as the command read it
/// once ([`crate::build::vendor::VendorInput::lock`]), and the repository
/// of each vendor at the commits it locks, read once, when first needed
/// ([`crate::plugin::hook::Approvals`]).
#[derive(Debug)]
pub struct LockContext {
    input: crate::build::vendor::VendorInput,
    home: crate::infra::home::Home,
    owners: OnceLock<std::result::Result<crate::config::trust::OwnerMap, String>>,
}

impl LockContext {
    /// The lock of `project` as the command read it.
    pub fn lock(&self, project: &crate::config::Project) -> Result<&crate::config::lock::Lock> {
        self.input.lock(project)
    }

    /// The repository of each vendor at the commits of the lock of
    /// `project` ([`crate::build::vendor_graph::owners_at`]), read once.
    pub fn owners(
        &self,
        project: &crate::config::Project,
    ) -> &std::result::Result<crate::config::trust::OwnerMap, String> {
        self.owners.get_or_init(|| {
            let lock = self.lock(project).map_err(|err| format!("{err:#}"))?;
            let tmp = self.home.tmp_dir().map_err(|err| format!("{err:#}"))?;
            Ok(crate::build::vendor_graph::owners_at(project, &tmp, lock))
        })
    }
}

/// One repository of a [`VendorIndex`]: lunar's (the main part, root
/// namespace `""`), or another repository with features, whose root
/// vendor.toml sets one top-level `namespace` below which its features,
/// members and headers (`include/<namespace>/`) lie.
#[derive(Debug, Clone, Default)]
pub struct RepoPart {
    /// The lunar.toml entry ID of the repository: the ID of its root
    /// vendor, `lunar` for a tree without vendor.toml.
    pub repo: String,
    /// Its root namespace: `""` for the main part.
    pub namespace: String,
    origin: Origin,
    /// The names of the top-level entries of its tree, skipped ones
    /// included.
    pub top_names: BTreeSet<String>,
    /// Every path below its top-level `include/`.
    pub include_paths: Vec<String>,
    /// Whether it has a top-level `include/` directory.
    pub has_include: bool,
    /// The directories of its vendors (`""` for its root vendor) that
    /// hold an `allow/` directory with files.
    pub allow_dirs: Vec<String>,
    /// The IDs of its vendors, the root first; empty without vendor.toml.
    pub vendors: Vec<String>,
}

impl RepoPart {
    /// Whether this is the main part: lunar's repository.
    pub fn is_main(&self) -> bool {
        self.namespace.is_empty()
    }

    /// Whether path `path` (from a repository root) belongs to this part
    /// rather than to the main one: it lies at or below its namespace, or
    /// at or below `include/<namespace>`. Never for the main part.
    fn routes(&self, path: &str) -> bool {
        routes(&self.namespace, path)
    }
}

/// Whether path `path` (from a repository root) belongs to the repository
/// with root namespace `namespace` rather than to the main one: it lies
/// at or below the namespace, or at or below `include/<namespace>`. Never
/// for the main repository (namespace `""`).
pub(crate) fn routes(namespace: &str, path: &str) -> bool {
    if namespace.is_empty() {
        return false;
    }
    let path = path.trim_end_matches('/');
    let first = |path: &str| path.split('/').next() == Some(namespace);
    first(path)
        || path
            .strip_prefix(INCLUDE_DIR)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(first)
}

/// One repository indexed on its own ([`VendorIndex::part_from_dir`],
/// [`VendorIndex::part_from_commit`]): its `requires` are not resolved
/// yet, which [`VendorIndex::compose`] does across every part before it
/// merges them.
#[derive(Debug, Clone)]
pub struct Part {
    /// The index of the repository alone, with one [`RepoPart`].
    index: VendorIndex,
    /// The problems of its vendor.toml files that stop the index; while
    /// there are any, `index` holds its vendors alone.
    stops: Vec<Problem>,
    /// The problems of its layout that stop the index once its `requires`
    /// resolve: member directories inside features and, for a part other
    /// than the main one, definitions outside its namespace.
    layout: Vec<Problem>,
}

impl Part {
    /// The repository's lunar.toml entry ID ([`RepoPart::repo`]).
    pub fn repo(&self) -> &str {
        self.index
            .parts
            .first()
            .map_or(LUNAR_VENDOR, |p| p.repo.as_str())
    }

    /// The repository's root vendor.toml; `None` without one.
    pub fn manifest(&self) -> Option<&VendorManifest> {
        self.index.vendor.as_ref()
    }

    /// Whether a vendor of the repository requires a vendor with features
    /// that the repository does not hold: its `requires` resolve only
    /// with other repositories ([`VendorIndex::compose_one`]).
    pub fn requires_others(&self) -> bool {
        let vendors = &self.index.vendors;
        vendors.iter().any(|vendor| {
            vendor
                .manifest
                .required()
                .any(|id| !vendors.iter().any(|v| v.id() == id))
        })
    }

    /// A part whose vendor.toml files have the problems `stops`: it holds
    /// its vendors alone, for the problems of their `requires`.
    fn stopped(
        part: RepoPart,
        vendor: Option<VendorManifest>,
        vendors: Vec<IndexedVendor>,
        stops: Vec<Problem>,
    ) -> Part {
        Part {
            index: VendorIndex {
                vendor,
                vendors,
                parts: vec![part],
                ..VendorIndex::default()
            },
            stops,
            layout: Vec::new(),
        }
    }

    /// The part of the built `index` of the repository `part` with root
    /// vendor.toml `vendor`, its declared plugins `plugins` attached, and
    /// the problems of its layout.
    fn built(
        mut index: VendorIndex,
        part: RepoPart,
        plugins: Vec<IndexedPlugin>,
        vendor: Option<VendorManifest>,
    ) -> Part {
        let mut layout = member_layout_problems(&index.vendors, &index.features);
        let mut part = part;
        part.has_include = index.has_include;
        part.allow_dirs = index.allow_dirs.clone();
        index.parts = vec![part];
        if !index.parts[0].is_main() {
            let dirs: Vec<&str> = index
                .features
                .keys()
                .chain(index.subsystems.keys())
                .chain(index.groups.keys())
                .map(String::as_str)
                .collect();
            layout.extend(crate::build::compose::layout_problems(
                &index.summary(),
                &dirs,
            ));
        }
        index.attach_plugins(plugins);
        index.vendor = vendor;
        Part {
            index,
            stops: Vec::new(),
            layout,
        }
    }
}

impl RepoPart {
    /// The part of a repository with root vendor.toml `vendor` (`None`:
    /// without one) and vendors `vendors`, read from `origin`.
    fn new(
        vendor: Option<&VendorManifest>,
        vendors: &[IndexedVendor],
        origin: Origin,
        top_names: BTreeSet<String>,
        include_paths: Vec<String>,
    ) -> RepoPart {
        RepoPart {
            repo: vendor.map_or(LUNAR_VENDOR, |v| v.id.as_str()).to_string(),
            namespace: vendor.map(|v| v.namespace.clone()).unwrap_or_default(),
            origin,
            top_names,
            include_paths,
            has_include: false,
            allow_dirs: Vec::new(),
            vendors: vendors.iter().map(|v| v.id().to_string()).collect(),
        }
    }
}

/// A data directory of a vendor's plugin ([`crate::plugin::hook`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDir {
    /// The plugin that declares it.
    pub plugin: String,
    /// The vendor whose vendor.toml lists the plugin.
    pub owner: String,
    /// The vendor at whose root it is: the owner or a vendor that
    /// requires the owner.
    pub vendor: String,
    /// The name of `data`.
    pub name: String,
    /// Its path from the repository root.
    pub dir: String,
}

/// A plugin that a vendor's vendor.toml declares, as the index read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedPlugin {
    /// The vendor whose vendor.toml lists it.
    pub vendor: String,
    /// The plugin's name (the last part of its directory).
    pub name: String,
    /// Its directory from the repository root.
    pub path: String,
    /// The bytes of its plugin.toml; `None` when the source has none.
    pub bytes: Option<Vec<u8>>,
    /// The stages of `hooks` of its plugin.toml, as written; empty when
    /// the file does not parse.
    pub hooks: Vec<String>,
}

impl IndexedPlugin {
    /// Whether its `hooks` list `stage`.
    pub fn hooks(&self, stage: &str) -> bool {
        self.hooks.iter().any(|h| h == stage)
    }
}

/// A directory holding `group.toml` (a vendor module group, not a feature).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedGroup {
    pub dir: String,
    pub text: String,
    /// Relative to the group directory.
    pub paths: Vec<String>,
}

/// The source of an index, kept so that [`VendorIndex::read_files`] reads
/// further files (sources for the checks) from the same place, whether the
/// index came from a commit or from a working tree.
#[derive(Debug, Clone, Default)]
enum Origin {
    /// Built from a file list in memory; no files can be read.
    #[default]
    None,
    Dir(PathBuf),
    Commit {
        tmp: PathBuf,
        repo: PathBuf,
        commit: String,
    },
}

impl Origin {
    /// [`VendorIndex::read_files`] of this source.
    fn read_files(&self, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        match self {
            Origin::None if paths.is_empty() => Ok(BTreeMap::new()),
            Origin::None => bail!("this vendor index cannot read files"),
            Origin::Dir(dir) => read_dir_files(dir, paths),
            Origin::Commit { tmp, repo, commit } => cat_files(tmp, repo, commit, paths),
        }
    }

    /// [`VendorIndex::read_files_if_present`] of this source.
    fn read_files_if_present(&self, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        match self {
            Origin::None if paths.is_empty() => Ok(BTreeMap::new()),
            Origin::None => bail!("this vendor index cannot read files"),
            Origin::Dir(dir) => {
                let present: Vec<String> = paths
                    .iter()
                    .filter(|path| dir.join(path).is_file())
                    .cloned()
                    .collect();
                read_dir_files(dir, &present)
            }
            Origin::Commit { tmp, repo, commit } => {
                read_commit_files(tmp, repo, commit, paths, true)
            }
        }
    }

    /// The files `paths` of a plugin or a vendor of this source, as
    /// [`read_declarations`] reads them from a working tree (never through
    /// a link); with `optional`, a path that is not there is left out.
    fn read_declarations(
        &self,
        paths: &[String],
        optional: bool,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        match self {
            Origin::Dir(dir) => read_declarations(dir, paths, optional),
            _ if optional => self.read_files_if_present(paths),
            _ => self.read_files(paths),
        }
    }

    /// [`VendorIndex::list_dir`] of this source.
    fn list_dir(&self, dir: &str) -> Result<Vec<String>> {
        let mut out = Vec::new();
        match self {
            Origin::None => {}
            Origin::Dir(root) => {
                use crate::plugin::tree;
                let path = root.join(dir);
                let cannot = |err: std::io::Error| {
                    Err(err).with_context(|| format!("cannot read {}", path.display()))
                };
                let mut opened = match fs::File::open(root) {
                    Ok(file) => file,
                    Err(err) => return cannot(err),
                };
                for name in dir.split('/').filter(|part| !part.is_empty()) {
                    opened = match tree::open_child(&opened, std::ffi::OsStr::new(name), true) {
                        Ok(file) => file,
                        // Not there, or not a directory: a link is never
                        // followed (openat answers ENOTDIR for one).
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) =>
                        {
                            return Ok(out);
                        }
                        Err(err) => return cannot(err),
                    };
                }
                let entries = match fs::read_dir(tree::child_path(&opened, ".")) {
                    Ok(entries) => entries,
                    Err(err) => return cannot(err),
                };
                for entry in entries {
                    let entry = entry.with_context(|| format!("cannot read {}", path.display()))?;
                    let kind = entry.file_type()?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else {
                        return Err(listing_error(format!(
                            "{} {dir}/ holds a file whose name is not UTF-8 ({}); a data directory holds files with UTF-8 names only",
                            codes::E_VENDOR,
                            name.to_string_lossy()
                        )));
                    };
                    if kind.is_symlink() {
                        return Err(listing_error(format!(
                            "{} {dir}/{name} is a symbolic link; a data directory holds regular files only, which lunar reads without following links",
                            codes::E_VENDOR
                        )));
                    }
                    if kind.is_file() {
                        out.push(format!("{dir}/{name}"));
                    }
                }
            }
            Origin::Commit { tmp, repo, commit } => {
                let listing = git::locked_output(
                    tmp,
                    repo,
                    &["ls-tree", "-z", commit, "--", &format!("{dir}/")],
                )
                .with_context(|| format!("cannot list {dir} of vendor commit {commit}"))?;
                let listing = String::from_utf8_lossy(&listing);
                for item in listing.split('\0').filter(|i| !i.is_empty()) {
                    // `<mode> <type> <object>\t<path>`: regular files only.
                    if let Some((meta, path)) = item.split_once('\t')
                        && meta.starts_with("100")
                    {
                        out.push(path.to_string());
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// [`VendorIndex::read_listed`] of this source.
    fn read_listed(&self, files: &[String], limit: u64) -> Result<BTreeMap<String, Vec<u8>>> {
        let Origin::Dir(root) = self else {
            return self.read_files(files);
        };
        use crate::plugin::tree;
        use std::io::Read as _;
        let mut out = BTreeMap::new();
        for file in files {
            let path = root.join(file);
            let read = || -> std::io::Result<Vec<u8>> {
                let mut dir = fs::File::open(root)?;
                let mut parts: Vec<&str> = file.split('/').filter(|p| !p.is_empty()).collect();
                let last = parts
                    .pop()
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                for name in parts {
                    dir = tree::open_child(&dir, std::ffi::OsStr::new(name), true)?;
                }
                let mut bytes = Vec::new();
                tree::open_regular(&dir, std::ffi::OsStr::new(last))?
                    .take(limit + 1)
                    .read_to_end(&mut bytes)?;
                Ok(bytes)
            };
            let bytes = read().with_context(|| format!("cannot read {}", path.display()))?;
            out.insert(file.clone(), bytes);
        }
        Ok(out)
    }
}

/// Only the `aliases` of a `manifest.toml`; every other field is ignored
/// here and checked by the manifest parser.
#[derive(Deserialize)]
struct DefinitionAliases {
    #[serde(default)]
    aliases: Vec<String>,
}

/// Only the `visibility` of a `manifest.toml`.
#[derive(Deserialize)]
struct DefinitionVisibility {
    visibility: Option<Visibility>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedName {
    /// The name as written.
    pub name: String,
    /// The IDs it stands for: the name itself when it is an ID, otherwise the
    /// features that list it as an alias, sorted by ID.
    pub ids: Vec<String>,
}

impl ResolvedName {
    pub fn is_alias(&self) -> bool {
        self.ids.len() != 1 || self.ids[0] != self.name
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub names: Vec<ResolvedName>,
    /// One warning for every alias used.
    pub warnings: Vec<String>,
}

impl Resolved {
    /// The resolved IDs in the order of the names, aliases expanded in place.
    pub fn ids(&self) -> Vec<String> {
        self.names.iter().flat_map(|n| n.ids.clone()).collect()
    }
}

/// Find the unique provider in an available vendor index. Duplicate declarations
/// are repository errors even when neither provider is selected.
pub fn provider(
    index: &VendorIndex,
    capability: Capability,
) -> Result<Option<&IndexedFeature>, ConfigError> {
    match index
        .providers
        .get(&capability)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        [] => Ok(None),
        [id] => Ok(index.features.get(id)),
        ids => Err(ConfigError::new(format!(
            "{} multiple features provide {}: {}",
            codes::E_PROV,
            capability.as_str(),
            index.labelled(ids)
        ))
        .with_hint("declare only one provider for this capability in the vendor source")),
    }
}

impl VendorIndex {
    /// Indexes a working tree (`--vendor-dir`).
    pub fn from_dir(dir: &Path) -> Result<Self> {
        Self::from_dir_report(dir)?.map_err(vendor_error)
    }

    /// [`from_dir`](Self::from_dir), with the vendor problems that stop the
    /// index (members, namespaces, vendor dependencies) returned as
    /// problems instead of an error. A root `vendor.toml` that does not
    /// parse is still an error.
    pub fn from_dir_report(dir: &Path) -> Result<std::result::Result<Self, Vec<Problem>>> {
        Self::compose(vec![Self::part_from_dir(dir)?])
    }

    /// Indexes `commit` of the git repository at `repo`.
    pub fn from_commit(tmp: &Path, repo: &Path, commit: &str) -> Result<Self> {
        Self::compose(vec![Self::part_from_commit(tmp, repo, commit)?])?.map_err(vendor_error)
    }

    /// Indexes the working tree `dir` as one repository, without resolving
    /// its `requires` ([`compose`](Self::compose) does).
    pub fn part_from_dir(dir: &Path) -> Result<Part> {
        // vendor.toml files and plugin.toml files are read through
        // directories only, never through a link: what they declare
        // decides what lunar reads and runs.
        let vendor =
            match read_declarations(dir, &[VENDOR_FILE.to_string()], true)?.remove(VENDOR_FILE) {
                Some(text) => Some(parse_vendor_manifest(&text)?),
                None => None,
            };
        let mut paths = Vec::new();
        walk(dir, "", vendor.as_ref(), &mut paths)?;
        let has_include = dir.join(INCLUDE_DIR).is_dir();
        let mut include_paths = Vec::new();
        if has_include {
            walk(dir, INCLUDE_DIR, None, &mut include_paths)?;
        }
        let top_names = fs::read_dir(dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<BTreeSet<String>>>()
            .with_context(|| format!("cannot read {}", dir.display()))?;
        let members = member_files(vendor.as_ref(), &paths);
        let texts = read_declarations(dir, &members, false)?;
        let VendorSet {
            vendors, problems, ..
        } = vendors_of(vendor.as_ref(), &texts, &paths);
        let part = RepoPart::new(
            vendor.as_ref(),
            &vendors,
            Origin::Dir(dir.to_path_buf()),
            top_names,
            include_paths,
        );
        if !problems.is_empty() {
            return Ok(Part::stopped(part, vendor, vendors, problems));
        }
        let root_allow = dir.join(crate::allow::ALLOW_DIR).is_dir();
        let allow_dirs = allow_dirs(&vendors, &paths, root_allow);
        let plugin_files = plugin_manifests(&vendors, |_| true);
        let plugin_texts = read_plugin_manifests(dir, &plugin_files);
        let data = data_dirs(&vendors, &plugin_texts);
        let plugins = indexed_plugins(&vendors, plugin_texts.clone());
        let (paths, data_problems) = without_data(paths, &data);
        let mut index = Self::build(paths, has_include, vendors, &mut |wanted| {
            read_dir_files(dir, wanted)
        })?;
        index.data_dirs = data;
        index.problems.extend(data_problems);
        index
            .problems
            .extend(crate::build::rust_runtime::index_problems(
                &index,
                &plugin_texts,
            ));
        index.allow_dirs = allow_dirs;
        Ok(Part::built(index, part, plugins, vendor))
    }

    /// Indexes `commit` of the git repository at `repo` as one repository,
    /// without resolving its `requires` ([`compose`](Self::compose) does).
    pub fn part_from_commit(tmp: &Path, repo: &Path, commit: &str) -> Result<Part> {
        let listing = git::locked_tree(tmp, repo, commit)
            .with_context(|| format!("cannot list the files of vendor commit {commit}"))?;
        let all: Vec<String> = git::tree_entries(&listing)
            .map(|entry| entry.map(|(_, path)| String::from_utf8_lossy(path).into_owned()))
            .collect::<Result<_>>()?;
        let has_include = all
            .iter()
            .any(|path| path.starts_with(&format!("{INCLUDE_DIR}/")));
        let root_allow = all
            .iter()
            .any(|path| path.starts_with(&format!("{}/", crate::allow::ALLOW_DIR)));
        let vendor = if all.iter().any(|path| path == VENDOR_FILE) {
            let files = cat_files(tmp, repo, commit, &[VENDOR_FILE.to_string()])?;
            Some(parse_vendor_manifest(&files[VENDOR_FILE])?)
        } else {
            None
        };
        let top_names: BTreeSet<String> = all.iter().map(|path| top(path).to_string()).collect();
        let include_paths: Vec<String> = all
            .iter()
            .filter(|path| path.starts_with(&format!("{INCLUDE_DIR}/")))
            .cloned()
            .collect();
        let paths: Vec<String> = all
            .into_iter()
            .filter(|path| !is_skipped(vendor.as_ref(), top(path)))
            .collect();
        let members = member_files(vendor.as_ref(), &paths);
        let texts = cat_files(tmp, repo, commit, &members)?;
        let VendorSet {
            vendors, problems, ..
        } = vendors_of(vendor.as_ref(), &texts, &paths);
        let part = RepoPart::new(
            vendor.as_ref(),
            &vendors,
            Origin::Commit {
                tmp: tmp.to_path_buf(),
                repo: repo.to_path_buf(),
                commit: commit.to_string(),
            },
            top_names,
            include_paths,
        );
        if !problems.is_empty() {
            return Ok(Part::stopped(part, vendor, vendors, problems));
        }
        let allow_dirs = allow_dirs(&vendors, &paths, root_allow);
        let plugin_files = plugin_manifests(&vendors, |file| paths.iter().any(|p| p == file));
        let plugin_texts = cat_files(tmp, repo, commit, &plugin_files)?;
        let data = data_dirs(&vendors, &plugin_texts);
        let plugins = indexed_plugins(&vendors, plugin_texts.clone());
        let (paths, data_problems) = without_data(paths, &data);
        let mut index = Self::build(paths, has_include, vendors, &mut |wanted| {
            cat_files(tmp, repo, commit, wanted)
        })?;
        index.data_dirs = data;
        index.problems.extend(data_problems);
        index
            .problems
            .extend(crate::build::rust_runtime::index_problems(
                &index,
                &plugin_texts,
            ));
        index.allow_dirs = allow_dirs;
        Ok(Part::built(index, part, plugins, vendor))
    }

    /// One index of the repositories `parts`, the main one (lunar's) first
    /// when there is one: `requires` resolved across the vendors of every
    /// part, the rules across repositories checked
    /// ([`crate::build::compose`]), and their features, vendors and
    /// plugins merged. The vendor problems that stop the index are
    /// returned as problems: a part without vendor.toml beside another,
    /// then those of each part's vendor.toml files with those of
    /// `requires`, then those of each part's layout, then those across
    /// repositories (vendor IDs, root namespaces, aliases, the region of
    /// absent vendors, Kconfig prefixes, paths below include/). Header
    /// destinations are not among them: the manifest check and the build
    /// judge those ([`Self::header_problems`]). The plugins of every part
    /// are kept, each with the vendor that declares it: its files are read
    /// from that vendor's repository ([`Self::read_files_in`]). The index
    /// of one repository is the index that repository has on its own.
    pub fn compose(parts: Vec<Part>) -> Result<std::result::Result<Self, Vec<Problem>>> {
        Self::compose_with(parts, false, None)
    }

    /// [`compose`](Self::compose) of `parts`, which leave out the
    /// repositories with features that could not be read: a hard
    /// `requires` that names a vendor of none of them is left unchecked
    /// ([`crate::build::vendor_manifest::resolve_with`]).
    pub fn compose_partial(parts: Vec<Part>) -> Result<std::result::Result<Self, Vec<Problem>>> {
        Self::compose_with(parts, true, None)
    }

    /// The index of the repository `repo` alone, its `requires` resolved
    /// and the rules across repositories checked against every part of
    /// `parts` ([`compose`](Self::compose)): what a command that reads one
    /// repository gets when that repository depends on another. The
    /// vendors it names but `repo` does not hold are left out with their
    /// repositories, as are the absent vendors and the `requires` of the
    /// vendors of the other parts.
    pub fn compose_one(
        parts: Vec<Part>,
        repo: &str,
    ) -> Result<std::result::Result<Self, Vec<Problem>>> {
        Self::compose_with(parts, false, Some(repo))
    }

    fn compose_with(
        parts: Vec<Part>,
        unread: bool,
        only: Option<&str>,
    ) -> Result<std::result::Result<Self, Vec<Problem>>> {
        // A repository without vendor.toml has no vendor to resolve
        // `requires` against or to claim its Kconfig prefix.
        if parts.len() > 1 {
            let manifestless: Vec<Problem> = parts
                .iter()
                .filter(|part| part.manifest().is_none())
                .map(|part| {
                    Problem::new(
                        codes::E_VENDOR,
                        None,
                        VENDOR_FILE,
                        format!(
                            "repository {} has no {VENDOR_FILE}; with another repository with features, every repository with features has a root {VENDOR_FILE}",
                            part.repo()
                        ),
                    )
                })
                .collect();
            if !manifestless.is_empty() {
                return Ok(Err(manifestless));
            }
        }
        let all_vendors: Vec<IndexedVendor> = parts
            .iter()
            .flat_map(|part| part.index.vendors.iter().cloned())
            .collect();
        let Resolution {
            absent,
            plugin_vendor_deps,
            problems: resolve_problems,
        } = crate::build::vendor_manifest::resolve_with(&all_vendors, unread);
        let mut stops: Vec<Problem> = parts.iter().flat_map(|p| p.stops.clone()).collect();
        stops.extend(resolve_problems);
        if !stops.is_empty() {
            return Ok(Err(stops));
        }
        let layout: Vec<Problem> = parts.iter().flat_map(|p| p.layout.clone()).collect();
        if !layout.is_empty() {
            return Ok(Err(layout));
        }
        let summaries: Vec<crate::build::compose::RepoSummary> =
            parts.iter().map(|p| p.index.summary()).collect();
        // An alias conflict across repositories stops the index too: which
        // repository an alias names must never depend on the merge.
        let stops = crate::build::compose::problems(&summaries, &absent);
        if !stops.is_empty() {
            return Ok(Err(stops));
        }
        if let Some(repo) = only {
            let Some(part) = parts.into_iter().find(|part| part.repo() == repo) else {
                anyhow::bail!("repository {repo} is not among the repositories indexed");
            };
            let mut index = part.index;
            let own = |id: &str| index.vendors.iter().any(|v| v.id() == id);
            let absent: Vec<AbsentVendor> = absent
                .into_iter()
                .filter_map(|mut vendor| {
                    vendor.declared_by.retain(|id| own(id));
                    (!vendor.declared_by.is_empty()).then_some(vendor)
                })
                .collect();
            let plugin_vendor_deps = plugin_vendor_deps
                .into_iter()
                .filter(|dep| own(&dep.declared_by))
                .collect();
            index.absent = absent;
            index.plugin_vendor_deps = plugin_vendor_deps;
            return Ok(Ok(index));
        }
        let mut parts = parts.into_iter();
        let Some(first) = parts.next() else {
            return Ok(Ok(Self::default()));
        };
        let mut index = first.index;
        let mut providers_of: BTreeMap<String, usize> =
            index.features.keys().map(|id| (id.clone(), 0)).collect();
        for (position, part) in parts.enumerate() {
            let other = part.index;
            providers_of.extend(other.features.keys().map(|id| (id.clone(), position + 1)));
            index.features.extend(other.features);
            index.subsystems.extend(other.subsystems);
            for (alias, ids) in other.aliases {
                let merged = index.aliases.entry(alias).or_default();
                merged.extend(ids);
                merged.sort();
                merged.dedup();
            }
            index.groups.extend(other.groups);
            // has_include stays the main repository's: a build stages the
            // include directory from it alone.
            index.vendors.extend(other.vendors);
            for (capability, ids) in other.providers {
                index.providers.entry(capability).or_default().extend(ids);
            }
            index.data_dirs.extend(other.data_dirs);
            index.plugins.extend(other.plugins);
            index.bindings.extend(other.bindings);
            index.problems.extend(other.problems);
            index.parts.extend(other.parts);
        }
        index.absent = absent;
        index.plugin_vendor_deps = plugin_vendor_deps;
        let spanning: Vec<(Capability, Vec<String>)> = index
            .providers
            .iter()
            .filter(|(_, ids)| {
                ids.iter()
                    .filter_map(|id| providers_of.get(id))
                    .collect::<BTreeSet<_>>()
                    .len()
                    > 1
            })
            .map(|(capability, ids)| (*capability, ids.clone()))
            .collect();
        for (capability, ids) in spanning {
            let problem = Problem::new(
                codes::E_PROV,
                None,
                MANIFEST_FILE,
                format!(
                    "multiple features provide {}: {}",
                    capability.as_str(),
                    index.labelled(&ids)
                ),
            );
            index.problems.push(problem);
        }
        Ok(Ok(index))
    }

    /// The header destinations `dests` of features of this index that
    /// write outside the include directory of their repository, or into
    /// that of another ([`crate::build::compose::header_problems`]).
    pub(crate) fn header_problems(
        &self,
        dests: &[crate::build::compose::HeaderDest],
    ) -> Vec<Problem> {
        let aliases = BTreeMap::new();
        let summaries: Vec<crate::build::compose::RepoSummary> = self
            .parts
            .iter()
            .map(|part| crate::build::compose::RepoSummary {
                repo: &part.repo,
                namespace: &part.namespace,
                vendors: &[],
                features: Vec::new(),
                aliases: &aliases,
                top_names: BTreeSet::new(),
                include_paths: Vec::new(),
            })
            .collect();
        crate::build::compose::header_problems(&summaries, dests)
    }

    /// What the rules across repositories read of this index of one
    /// repository.
    fn summary(&self) -> crate::build::compose::RepoSummary<'_> {
        let part = &self.parts[0];
        crate::build::compose::RepoSummary {
            repo: &part.repo,
            namespace: &part.namespace,
            vendors: &self.vendors,
            features: self.features.keys().map(String::as_str).collect(),
            aliases: &self.aliases,
            top_names: part.top_names.iter().map(String::as_str).collect(),
            include_paths: part.include_paths.iter().map(String::as_str).collect(),
        }
    }

    /// The vendor that owns feature (or directory) `id`: the vendor with
    /// the longest namespace that `id` lies in (a member's namespace is its
    /// directory; the root namespace of lunar's repository is `""`, that of
    /// another repository with features its one top-level name), otherwise
    /// `lunar` (the root vendor of a repository without `vendor.toml`).
    pub fn vendor_of(&self, id: &str) -> &str {
        self.vendor_entry_of(id)
            .map(IndexedVendor::id)
            .unwrap_or(LUNAR_VENDOR)
    }

    /// Feature (or path) `id` below the namespace of the vendor that owns
    /// it: `sched/x` for `oems/acme/sched/x` of a member whose
    /// namespace is `oems/acme`, `id` itself for the root vendor.
    pub fn local_id<'a>(&self, id: &'a str) -> &'a str {
        match self.vendor_entry_of(id) {
            Some(vendor) if !vendor.manifest.namespace.is_empty() => id
                .strip_prefix(vendor.manifest.namespace.as_str())
                .map(|rest| rest.strip_prefix('/').unwrap_or(rest))
                .unwrap_or(id),
            _ => id,
        }
    }

    /// Whether feature `id` is a test fixture: below `tests/` of the
    /// vendor that owns it.
    pub fn is_test(&self, id: &str) -> bool {
        self.local_id(id).starts_with("tests/")
    }

    /// The hardware driver directory that feature (or path) `id` lies in:
    /// `hw` below the namespace of the vendor that owns it (`hw` for the
    /// root vendor, `<namespace>/hw` for a member); `None` outside one.
    pub fn hw_dir<'a>(&self, id: &'a str) -> Option<&'a str> {
        let local = self.local_id(id);
        let rest = local.strip_prefix("hw/")?;
        if rest.is_empty() {
            return None;
        }
        Some(&id[..id.len() - local.len() + "hw".len()])
    }

    /// The Kconfig symbol prefix of every vendor
    /// ([`vendor_symbol_prefix`](crate::build::manifest::options::vendor_symbol_prefix))
    /// with the vendor's ID, longest prefix first; the root vendor's alone
    /// without `vendor.toml`.
    pub fn symbol_prefixes(&self) -> Vec<(String, &str)> {
        use crate::build::manifest::options::vendor_symbol_prefix;
        let mut prefixes: Vec<(String, &str)> = if self.vendors.is_empty() {
            vec![(vendor_symbol_prefix(LUNAR_VENDOR), LUNAR_VENDOR)]
        } else {
            self.vendors
                .iter()
                .map(|v| (vendor_symbol_prefix(v.id()), v.id()))
                .collect()
        };
        prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        prefixes
    }

    /// The optional vendor that is not loaded and owns Kconfig symbol
    /// `symbol` by its prefix: its prefix is the longest that the symbol
    /// starts with, longer than that of every loaded vendor. References to
    /// such a symbol are checked only in a project that loads the vendor.
    pub fn absent_symbol_vendor(&self, symbol: &str) -> Option<&AbsentVendor> {
        use crate::build::manifest::options::vendor_symbol_prefix;
        if self.absent.is_empty() {
            return None;
        }
        let matches = |prefix: &str| symbol.len() > prefix.len() && symbol.starts_with(prefix);
        let loaded = self
            .symbol_prefixes()
            .into_iter()
            .filter(|(prefix, _)| matches(prefix))
            .map(|(prefix, _)| prefix.len())
            .max();
        self.absent
            .iter()
            .map(|vendor| (vendor_symbol_prefix(&vendor.id), vendor))
            .filter(|(prefix, _)| matches(prefix) && loaded.is_none_or(|len| len < prefix.len()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, vendor)| vendor)
    }

    /// The title of the generated `lunar/Kconfig` menu: the `name` of the
    /// root `vendor.toml`, or the root vendor's ID without one.
    pub fn menu_title(&self) -> &str {
        self.vendor
            .as_ref()
            .map_or(LUNAR_VENDOR, |v| v.name.as_str())
    }

    /// The menus of the generated `lunar/Kconfig`: the main one titled
    /// [`menu_title`](Self::menu_title), and a submenu for each other
    /// repository, in the order of the parts (by entry ID; a build sorts
    /// them as lunar.toml writes the entries), titled with the `name` of
    /// its root vendor.
    pub fn menu(&self) -> crate::build::feature::Menu {
        let subs = self
            .parts
            .iter()
            .filter(|part| !part.is_main())
            .map(|part| crate::build::feature::SubMenu {
                namespace: part.namespace.clone(),
                title: self
                    .vendors
                    .iter()
                    .find(|v| v.id() == part.repo)
                    .map_or(part.repo.clone(), |v| v.manifest.name.clone()),
            })
            .collect();
        crate::build::feature::Menu {
            title: self.menu_title().to_string(),
            subs,
        }
    }

    /// The [`IndexedVendor`] behind [`vendor_of`](Self::vendor_of); `None`
    /// without `vendor.toml`.
    pub fn vendor_entry_of(&self, id: &str) -> Option<&IndexedVendor> {
        self.vendors
            .iter()
            .filter(|v| covers(&v.manifest.namespace, id))
            .max_by_key(|v| v.manifest.namespace.len())
    }

    pub fn target(&self, id: &str) -> Target<'_> {
        if self.features.contains_key(id) || self.aliases.contains_key(id) {
            return Target::Found;
        }
        let loaded = self.vendor_entry_of(id).map(|v| v.manifest.namespace.len());
        self.absent
            .iter()
            .filter(|v| {
                covers(&v.namespace, id) && loaded.is_none_or(|len| len < v.namespace.len())
            })
            .max_by_key(|v| v.namespace.len())
            .map_or(Target::Unknown, Target::Absent)
    }

    pub fn absent_reason(&self, id: &str) -> Option<String> {
        match self.target(id) {
            Target::Absent(vendor) => Some(vendor.reason()),
            _ => None,
        }
    }

    pub fn target_suffix(&self, id: &str) -> String {
        self.absent_reason(id)
            .map_or_else(String::new, |why| format!(": {why}"))
    }

    /// The effective visibility of feature `id` and where it comes from:
    /// the `visibility` of its `manifest.toml`, otherwise that of its
    /// vendor (see [`vendor_entry_of`](Self::vendor_entry_of)). `None`
    /// when the feature sets none and the repository has no `vendor.toml`.
    pub fn visibility_of(&self, id: &str) -> Option<(Visibility, VisibilitySource)> {
        if let Some(own) = self.features.get(id).and_then(|f| f.visibility) {
            return Some((own, VisibilitySource::Feature));
        }
        self.vendor_entry_of(id)
            .map(|v| (v.manifest.visibility, VisibilitySource::Vendor))
    }

    /// Feature IDs joined with `, `, each followed by its vendor in
    /// parentheses when the repository has more than one vendor.
    pub fn labelled(&self, ids: &[String]) -> String {
        ids.iter()
            .map(|id| self.label(id))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Feature ID `id`, followed by `(vendor <id>)` when the repository has
    /// more than one vendor.
    pub fn label(&self, id: &str) -> String {
        if self.vendors.len() > 1 {
            format!("{id} (vendor {})", self.vendor_of(id))
        } else {
            id.to_string()
        }
    }

    /// Sets the declared plugins `plugins` and binds the features to them
    /// ([`crate::build::binding::bind`]), recording each `E-PLUGIN-REF`.
    pub fn attach_plugins(&mut self, plugins: Vec<IndexedPlugin>) {
        self.plugins = plugins;
        let (bindings, problems) = crate::build::binding::bind(self);
        self.bindings = bindings;
        self.problems.extend(problems);
    }

    /// The plugin that feature `id` names, if it names one.
    pub fn plugin_of(&self, id: &str) -> Option<&str> {
        self.bindings.get(id).map(String::as_str)
    }

    /// The features that name the plugin `name`, sorted.
    pub fn bound_to<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.bindings
            .iter()
            .filter(move |(_, plugin)| *plugin == name)
            .map(|(id, _)| id.as_str())
    }

    /// The plugin `name` that vendor `vendor` declares.
    pub fn declared_plugin(&self, vendor: &str, name: &str) -> Option<&IndexedPlugin> {
        self.plugins
            .iter()
            .find(|p| p.vendor == vendor && p.name == name)
    }

    /// The plugin that feature `id` names, as its own vendor declares it.
    pub fn bound_plugin(&self, id: &str) -> Option<&IndexedPlugin> {
        self.declared_plugin(self.vendor_of(id), self.plugin_of(id)?)
    }

    /// The vendor with ID `id`.
    pub fn vendor_by_id(&self, id: &str) -> Option<&IndexedVendor> {
        self.vendors.iter().find(|v| v.id() == id)
    }

    /// The vendor without features with ID `id`.
    pub fn featureless_by_id(
        &self,
        id: &str,
    ) -> Option<&crate::build::vendor_graph::FeaturelessVendor> {
        self.featureless.iter().find(|v| v.id == id)
    }

    /// The vendor.toml of vendor `id`: a vendor of the index or a vendor
    /// without features of the project.
    pub fn manifest_of(&self, id: &str) -> Option<&VendorManifest> {
        self.vendor_by_id(id)
            .map(|v| &v.manifest)
            .or_else(|| self.featureless_by_id(id).map(|v| &v.manifest))
    }

    /// Whether features of vendor `from` may name features of vendor `to`: the
    /// same vendor, or one that `from` lists in `requires`. `from` may be a
    /// vendor without features, whose plugins select so.
    pub fn may_depend(&self, from: &str, to: &str) -> bool {
        from == to
            || self
                .manifest_of(from)
                .is_some_and(|m| m.required().any(|id| id == to))
    }

    /// [`VendorIndex::may_depend`] through a hard entry only: the same
    /// vendor, or one that `from` lists in `requires` without `optional`,
    /// which is always loaded when `from` is.
    pub fn may_depend_hard(&self, from: &str, to: &str) -> bool {
        from == to
            || self
                .manifest_of(from)
                .is_some_and(|m| m.hard_required().any(|id| id == to))
    }

    /// The repositories the index holds, the main one first
    /// ([`RepoPart`]); none for an index built in memory.
    pub fn parts(&self) -> &[RepoPart] {
        &self.parts
    }

    /// Binds the index to the lock that `input` reads for the project, as
    /// the project's vendor graph is checked against it
    /// ([`crate::build::vendor_graph::attach`]); `home` reads the locked
    /// commits.
    pub(crate) fn bind_lock(
        &mut self,
        input: &crate::build::vendor::VendorInput,
        home: &crate::infra::home::Home,
    ) {
        self.context = Some(std::sync::Arc::new(LockContext {
            input: input.clone(),
            home: home.clone(),
            owners: OnceLock::new(),
        }));
    }

    /// The lock the index is bound to ([`bind_lock`](Self::bind_lock)).
    pub fn lock_context(&self) -> Option<&LockContext> {
        self.context.as_deref()
    }

    /// The part that holds the paths no other part owns: the main part
    /// (lunar's), or the first part of an index without one.
    fn primary(&self) -> Option<&RepoPart> {
        self.parts
            .iter()
            .find(|p| p.is_main())
            .or_else(|| self.parts.first())
    }

    /// The position in [`parts`](Self::parts) of the part that owns path
    /// `path` (a feature ID or a path from a repository root): the part
    /// other than the main one whose namespace is the first name of the
    /// path, or that `include/<namespace>/` it lies in; the primary part
    /// otherwise. Root-level files of a part other than the main one
    /// (its vendor.toml, `allow/`) are never reached so, in an index with
    /// a main part.
    fn part_index(&self, path: &str) -> Option<usize> {
        self.parts
            .iter()
            .position(|p| p.routes(path))
            .or_else(|| self.parts.iter().position(|p| p.is_main()))
            .or_else(|| (!self.parts.is_empty()).then_some(0))
    }

    /// The lunar.toml entry ID of the repository that owns feature (or
    /// path) `id` ([`part_index`](Self::part_index)); `lunar` for an index
    /// built in memory.
    pub fn repository_of(&self, id: &str) -> &str {
        self.part_index(id)
            .map_or(LUNAR_VENDOR, |i| self.parts[i].repo.as_str())
    }

    /// The lunar.toml entry ID of the repository that owns feature `id`
    /// when it is not lunar's ([`repository_of`](Self::repository_of));
    /// `None` for lunar's repository and in an index built in memory.
    pub fn other_repository_of(&self, id: &str) -> Option<&str> {
        self.part_index(id)
            .map(|i| &self.parts[i])
            .filter(|part| !part.is_main())
            .map(|part| part.repo.as_str())
    }

    /// Whether the vendor `vendor` is not a vendor of a repository other
    /// than the main one (lunar's): true for the vendors of the main part,
    /// for the vendors without features of the project and for every
    /// vendor of an index built in memory.
    pub fn is_main_repository(&self, vendor: &str) -> bool {
        !self
            .parts
            .iter()
            .any(|p| !p.is_main() && p.vendors.iter().any(|v| v == vendor))
    }

    /// The lunar.toml entry ID of the repository whose vendors include
    /// `vendor`; that of the primary part (`lunar` for an index built in
    /// memory) for any other vendor.
    pub fn repository_of_vendor(&self, vendor: &str) -> &str {
        self.parts
            .iter()
            .find(|p| p.vendors.iter().any(|v| v == vendor))
            .or_else(|| self.primary())
            .map_or(LUNAR_VENDOR, |p| p.repo.as_str())
    }

    /// `paths` grouped by the part that owns each, in the order of the
    /// parts; `None` for an index built in memory.
    fn routed(&self, paths: &[String]) -> Option<Vec<(&Origin, Vec<String>)>> {
        if self.parts.is_empty() {
            return None;
        }
        let mut groups: Vec<Vec<String>> = vec![Vec::new(); self.parts.len()];
        for path in paths {
            if let Some(i) = self.part_index(path) {
                groups[i].push(path.clone());
            }
        }
        Some(
            self.parts
                .iter()
                .zip(groups)
                .filter(|(_, paths)| !paths.is_empty())
                .map(|(part, paths)| (&part.origin, paths))
                .collect(),
        )
    }

    /// The working tree the main part (or the only part) was read from;
    /// `None` for a commit or an index built in memory, whatever another
    /// repository with features was read from.
    pub fn dir(&self) -> Option<&Path> {
        match &self.primary()?.origin {
            Origin::Dir(dir) => Some(dir),
            Origin::None | Origin::Commit { .. } => None,
        }
    }

    /// The commit the main part (or the only part) was read from; `None`
    /// for a working tree or an index built in memory.
    pub fn commit(&self) -> Option<&str> {
        match &self.primary()?.origin {
            Origin::Commit { commit, .. } => Some(commit),
            Origin::None | Origin::Dir(_) => None,
        }
    }

    /// Reads files of the indexed source (paths relative to the repository
    /// root) from the commit or the working tree the index was built from,
    /// each from the part that owns it ([`repository_of`](Self::repository_of)).
    pub fn read_files(&self, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        let Some(groups) = self.routed(paths) else {
            return Origin::None.read_files(paths);
        };
        let mut out = BTreeMap::new();
        for (origin, paths) in groups {
            out.extend(origin.read_files(&paths)?);
        }
        Ok(out)
    }

    /// Like [`read_files`](Self::read_files), but a path that does not exist
    /// in the source is left out of the result instead of failing the read.
    /// Any other failure (git, I/O) is still an error.
    pub fn read_files_if_present(&self, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        let Some(groups) = self.routed(paths) else {
            return Origin::None.read_files_if_present(paths);
        };
        let mut out = BTreeMap::new();
        for (origin, paths) in groups {
            out.extend(origin.read_files_if_present(&paths)?);
        }
        Ok(out)
    }

    /// The files directly in directory `dir` (relative to the repository
    /// root) of the indexed source, as paths from the root, sorted; none
    /// when it does not exist. The part that owns `dir` is listed
    /// ([`repository_of`](Self::repository_of)). Links and other special
    /// files are left out of a commit's listing. In a working tree `dir`
    /// is reached through directories only, as in a commit: none when a
    /// part of it is a link (the root itself may be one); a link or a name
    /// that is not UTF-8 in it is an `E-VENDOR` error, as lunar neither
    /// follows nor renames what it reads.
    pub fn list_dir(&self, dir: &str) -> Result<Vec<String>> {
        match self.part_index(dir) {
            Some(i) => self.parts[i].origin.list_dir(dir),
            None => Origin::None.list_dir(dir),
        }
    }

    /// Reads `files` (paths from the repository root, as
    /// [`list_dir`](Self::list_dir) gives them) of the indexed source, at
    /// most `limit` + 1 bytes of each so that the caller sees one over
    /// `limit`, each from the part that owns it. In a working tree each
    /// file is opened below its directory, which is reached from the root
    /// through directories only, and neither is followed when it is a
    /// link.
    pub fn read_listed(&self, files: &[String], limit: u64) -> Result<BTreeMap<String, Vec<u8>>> {
        let Some(groups) = self.routed(files) else {
            return Origin::None.read_listed(files, limit);
        };
        let mut out = BTreeMap::new();
        for (origin, files) in groups {
            out.extend(origin.read_listed(&files, limit)?);
        }
        Ok(out)
    }

    /// The part of repository `repo` (its lunar.toml entry ID): the part
    /// with that ID or, in an index of one repository, that part whatever
    /// its ID; `None` for an index built in memory. In an index of several
    /// repositories an ID that none has is an error: a read never falls
    /// back to another repository.
    fn repo_part(&self, repo: &str) -> Result<Option<&RepoPart>> {
        match self.parts.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(only)),
            parts => match parts.iter().find(|p| p.repo == repo) {
                Some(part) => Ok(Some(part)),
                None => bail!("the vendor index holds no repository {repo}"),
            },
        }
    }

    /// The source of repository `repo` ([`repo_part`](Self::repo_part)):
    /// [`Origin::None`] for an index built in memory.
    fn origin_in(&self, repo: &str) -> Result<&Origin> {
        static IN_MEMORY: Origin = Origin::None;
        Ok(self
            .repo_part(repo)?
            .map_or(&IN_MEMORY, |part| &part.origin))
    }

    /// The working tree repository `repo` was read from; `None` for a
    /// commit, an index built in memory and a repository the index does
    /// not hold. For an index of one repository, [`dir`](Self::dir).
    pub fn dir_of(&self, repo: &str) -> Option<&Path> {
        match &self.repo_part(repo).ok()??.origin {
            Origin::Dir(dir) => Some(dir),
            Origin::None | Origin::Commit { .. } => None,
        }
    }

    /// The commit repository `repo` was read from; `None` for a working
    /// tree, an index built in memory and a repository the index does not
    /// hold. For an index of one repository, [`commit`](Self::commit).
    pub fn commit_of(&self, repo: &str) -> Option<&str> {
        match &self.repo_part(repo).ok()??.origin {
            Origin::Commit { commit, .. } => Some(commit),
            Origin::None | Origin::Dir(_) => None,
        }
    }

    /// [`read_files`](Self::read_files) of repository `repo` alone (its
    /// lunar.toml entry ID; paths from its root), whatever part the paths
    /// would be routed to: the files of a plugin or a data directory are
    /// read from the repository of the vendor that declares or holds them,
    /// as the root vendor of another repository has its plugins and data
    /// directories anywhere in that repository. An index built in memory
    /// or of one repository reads as [`read_files`](Self::read_files).
    pub fn read_files_in(&self, repo: &str, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        self.origin_in(repo)?.read_declarations(paths, false)
    }

    /// [`read_files_if_present`](Self::read_files_if_present) of
    /// repository `repo` alone ([`read_files_in`](Self::read_files_in)).
    pub fn read_files_if_present_in(
        &self,
        repo: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        self.origin_in(repo)?.read_declarations(paths, true)
    }

    /// [`list_dir`](Self::list_dir) of repository `repo` alone
    /// ([`read_files_in`](Self::read_files_in)), with the same rules for
    /// links and names.
    pub fn list_dir_in(&self, repo: &str, dir: &str) -> Result<Vec<String>> {
        self.origin_in(repo)?.list_dir(dir)
    }

    /// [`read_listed`](Self::read_listed) of repository `repo` alone
    /// ([`read_files_in`](Self::read_files_in)), with the same rules for
    /// links.
    pub fn read_listed_in(
        &self,
        repo: &str,
        files: &[String],
        limit: u64,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        self.origin_in(repo)?.read_listed(files, limit)
    }

    /// The vendor of repository `repo` whose directory holds `path` (from
    /// that repository's root): the one with the longest directory, the
    /// root vendor's being the whole repository; `None` without
    /// vendor.toml. Unlike [`vendor_entry_of`](Self::vendor_entry_of) it
    /// never looks at another repository, whose namespace a path at the
    /// root of `repo` need not lie in.
    pub fn vendor_in(&self, repo: &str, path: &str) -> Option<&IndexedVendor> {
        self.vendors
            .iter()
            .filter(|v| self.repository_of_vendor(v.id()) == repo)
            .filter(|v| covers(&v.dir, path))
            .max_by_key(|v| v.dir.len())
    }

    /// Builds the index from the repository's file list (relative paths with
    /// `/`, top-level skipped directories already removed) and a reader for
    /// the few files whose text is kept.
    fn build(
        mut paths: Vec<String>,
        has_include: bool,
        vendors: Vec<IndexedVendor>,
        read: &mut ReadFiles<'_>,
    ) -> Result<Self> {
        paths.sort();
        let mut index = VendorIndex {
            has_include,
            vendors,
            ..Default::default()
        };
        let mut manifest_dirs = BTreeSet::new();
        let mut subsystem_dirs = BTreeSet::new();
        let mut group_dirs = BTreeSet::new();
        for path in &paths {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            match name {
                MANIFEST_FILE => manifest_dirs.insert(dir),
                SUBSYSTEM_FILE => subsystem_dirs.insert(dir),
                GROUP_FILE => group_dirs.insert(dir),
                _ => false,
            };
        }
        let file_of = |dir: &str, file: &str| {
            if dir.is_empty() {
                file.to_string()
            } else {
                format!("{dir}/{file}")
            }
        };
        let problems = &mut index.problems;

        let mut features: Vec<&str> = Vec::new();
        for &dir in &manifest_dirs {
            let file = file_of(dir, MANIFEST_FILE);
            if dir.is_empty() {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    None,
                    file,
                    "manifest.toml at the repository root; a feature is a directory below the root",
                ));
            } else if let Some(outer) = manifest_dirs.iter().find(|o| below(dir, o)) {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    Some(outer),
                    file,
                    format!("manifest.toml inside the feature {outer}; features cannot be nested"),
                ));
            } else if !is_feature_id(dir) {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    None,
                    file,
                    format!(
                        "{dir:?} is not a valid feature ID: 1 to {MAX_FEATURE_ID_DEPTH} directory names of lower-case letters, digits and '_'"
                    ),
                ));
            } else {
                features.push(dir);
            }
        }
        let mut subsystems = Vec::new();
        for &dir in &subsystem_dirs {
            let file = file_of(dir, SUBSYSTEM_FILE);
            let leaf = manifest_dirs
                .iter()
                .find(|leaf| dir == **leaf || below(dir, leaf));
            if dir.is_empty() {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    None,
                    file,
                    "subsystem.toml at the repository root; it belongs in an intermediate directory",
                ));
            } else if let Some(leaf) = leaf {
                let message = if dir == *leaf {
                    "subsystem.toml next to the feature's definition; it belongs in an intermediate directory".to_string()
                } else {
                    format!(
                        "subsystem.toml inside the feature {leaf}; it belongs in an intermediate directory"
                    )
                };
                problems.push(Problem::new(codes::E_LAYOUT, Some(leaf), file, message));
            } else {
                subsystems.push(dir);
            }
        }

        let mut wanted: Vec<String> = Vec::new();
        for dir in &features {
            for name in V2_FILES {
                let path = format!("{dir}/{name}");
                if paths.binary_search(&path).is_ok() {
                    wanted.push(path);
                }
            }
        }
        wanted.extend(subsystems.iter().map(|dir| file_of(dir, SUBSYSTEM_FILE)));
        let mut groups = Vec::new();
        for &dir in &group_dirs {
            let file = file_of(dir, GROUP_FILE);
            let feature = manifest_dirs
                .iter()
                .find(|leaf| dir == **leaf || below(dir, leaf) || below(leaf, dir));
            if dir.is_empty() {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    None,
                    file,
                    "group.toml at the repository root; a module group is a directory below the root",
                ));
            } else if let Some(feature) = feature {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    Some(dir),
                    file,
                    format!(
                        "group.toml and the feature {feature} overlap; a module group directory is not a feature and holds none"
                    ),
                ));
            } else if let Some(outer) = group_dirs.iter().find(|o| below(dir, o)) {
                problems.push(Problem::new(
                    codes::E_LAYOUT,
                    Some(dir),
                    file,
                    format!("group.toml inside the module group {outer}"),
                ));
            } else {
                groups.push(dir);
                wanted.push(file);
            }
        }
        let mut bytes = read(&wanted)?;
        let mut text_of = |path: &str, feature: Option<&str>, problems: &mut Vec<Problem>| {
            let raw = bytes.remove(path)?;
            match definition_text(path, raw) {
                Ok(text) => Some(text),
                Err(_) => {
                    problems.push(Problem::new(
                        codes::E_PARSE,
                        feature,
                        path,
                        "the file is not valid UTF-8",
                    ));
                    None
                }
            }
        };

        for dir in groups {
            let file = file_of(dir, GROUP_FILE);
            if let Some(text) = text_of(&file, Some(dir), problems) {
                let prefix = format!("{dir}/");
                let start = paths.partition_point(|p| p.as_str() < prefix.as_str());
                let group_paths = paths[start..]
                    .iter()
                    .take_while(|p| p.starts_with(&prefix))
                    .map(|p| p[prefix.len()..].to_string())
                    .collect();
                index.groups.insert(
                    dir.to_string(),
                    IndexedGroup {
                        dir: dir.to_string(),
                        text,
                        paths: group_paths,
                    },
                );
            }
        }
        for dir in subsystems {
            let file = file_of(dir, SUBSYSTEM_FILE);
            if let Some(text) = text_of(&file, None, problems) {
                index.subsystems.insert(dir.to_string(), text);
            }
        }
        for dir in features {
            let prefix = format!("{dir}/");
            let start = paths.partition_point(|p| p.as_str() < prefix.as_str());
            let feature_paths: Vec<String> = paths[start..]
                .iter()
                .take_while(|p| p.starts_with(&prefix))
                .map(|p| p[prefix.len()..].to_string())
                .collect();
            let mut texts = BTreeMap::new();
            for name in V2_FILES {
                if let Some(text) = text_of(&format!("{prefix}{name}"), Some(dir), problems) {
                    texts.insert(name.to_string(), text);
                }
            }
            let mut aliases = Vec::new();
            let definition = MANIFEST_FILE;
            if let Some(text) = texts.get(definition) {
                match toml::from_str::<DefinitionAliases>(text) {
                    Ok(parsed) => aliases = parsed.aliases,
                    Err(err) => problems.push(
                        Problem::new(
                            codes::E_PARSE,
                            Some(dir),
                            format!("{prefix}{definition}"),
                            err.message().trim_end().to_string(),
                        )
                        .at_line(err.span().map(|span| line_of(text, span.start)))
                        .at_column(err.span().map(|span| column_of(text, span.start))),
                    ),
                }
            }
            let visibility = texts
                .get(MANIFEST_FILE)
                .and_then(|text| toml::from_str::<DefinitionVisibility>(text).ok())
                .and_then(|parsed| parsed.visibility);
            index.features.insert(
                dir.to_string(),
                IndexedFeature {
                    id: dir.to_string(),
                    texts,
                    facts: FactState::of(&feature_paths),
                    paths: feature_paths,
                    aliases,
                    visibility,
                },
            );
        }
        for feature in index.features.values() {
            let Some(text) = feature.texts.get(MANIFEST_FILE) else {
                continue;
            };
            // Index only the interface payload here, as aliases are indexed
            // independently of full per-feature validation.
            let Ok(raw) = toml::from_str::<toml::Value>(text) else {
                continue;
            };
            let Some(raw) = raw.get("provides") else {
                continue;
            };
            match raw.clone().try_into::<Provides>() {
                Ok(provides) => {
                    for capability in Capability::ALL {
                        if provides.contains(capability) {
                            index
                                .providers
                                .entry(capability)
                                .or_default()
                                .push(feature.id.clone());
                        }
                    }
                }
                Err(err) => index.problems.push(Problem::new(
                    codes::E_PARSE,
                    Some(&feature.id),
                    feature.file(MANIFEST_FILE),
                    err.message(),
                )),
            }
        }
        for (capability, ids) in &index.providers {
            if ids.len() > 1 {
                index.problems.push(Problem::new(
                    codes::E_PROV,
                    None,
                    MANIFEST_FILE,
                    format!(
                        "multiple features provide {}: {}",
                        capability.as_str(),
                        index.labelled(ids)
                    ),
                ));
            }
        }
        index.collect_aliases();
        index.runtime = crate::build::rust_runtime::of(&index).ok().flatten();
        crate::build::facts::settle(&mut index);
        Ok(index)
    }

    fn collect_aliases(&mut self) {
        for feature in self.features.values() {
            let file = feature.file(MANIFEST_FILE);
            let id = Some(feature.id.as_str());
            for (position, alias) in feature.aliases.iter().enumerate() {
                if !is_feature_id(alias) {
                    self.problems.push(Problem::new(
                        codes::E_REL,
                        id,
                        &file,
                        format!(
                            "alias {alias:?} is not an old feature name (1 to {MAX_FEATURE_ID_DEPTH} segments of lower-case letters, digits and '_', joined by '/')"
                        ),
                    ));
                } else if feature.aliases[..position].contains(alias) {
                    self.problems.push(Problem::new(
                        codes::E_REL,
                        id,
                        &file,
                        format!("alias {alias} is listed more than once"),
                    ));
                } else if self.features.contains_key(alias) {
                    self.problems.push(Problem::new(
                        codes::E_REL,
                        id,
                        &file,
                        format!("alias {alias} is also the ID of a feature"),
                    ));
                } else {
                    self.aliases
                        .entry(alias.clone())
                        .or_default()
                        .push(feature.id.clone());
                }
            }
        }
    }

    /// The IDs `name` stands for: itself when it is an ID, the features
    /// that list it as an alias otherwise, `None` when it is neither. A
    /// [`FeatureIds`](crate::config::device::FeatureIds) lookup.
    pub fn ids_of(&self, name: &str) -> Option<Vec<String>> {
        if self.features.contains_key(name) {
            Some(vec![name.to_string()])
        } else {
            self.aliases.get(name).cloned()
        }
    }

    /// Resolves feature names (from a profile or any other list) to IDs. A
    /// name that is an ID stays; otherwise it is looked up in the aliases and
    /// expands to every ID that lists it, sorted by ID, with a warning. An
    /// unknown name is an error that suggests the closest IDs.
    pub fn resolve(&self, names: &[String]) -> Result<Resolved, ConfigError> {
        let mut resolved = Resolved::default();
        let mut problems = Vec::new();
        for name in names {
            if self.features.contains_key(name) {
                resolved.names.push(ResolvedName {
                    name: name.clone(),
                    ids: vec![name.clone()],
                });
            } else if let Some(ids) = self.aliases.get(name) {
                resolved.warnings.push(format!(
                    "feature name {name} is an alias of {}; use the ID{} instead",
                    ids.join(", "),
                    if ids.len() == 1 { "" } else { "s" }
                ));
                resolved.names.push(ResolvedName {
                    name: name.clone(),
                    ids: ids.clone(),
                });
            } else {
                let mut problem = match self.target(name) {
                    Target::Absent(vendor) => format!(
                        "feature {name} belongs to vendor {}, which is not loaded ({})",
                        vendor.id,
                        vendor.optional_for()
                    ),
                    _ => format!("feature {name} does not exist in the vendor source"),
                };
                let close = self.closest(name);
                if !close.is_empty() {
                    problem.push_str(&format!(" (did you mean {}?)", close.join(", ")));
                }
                let unreadable = self
                    .problems
                    .iter()
                    .filter(|p| p.code == codes::E_PARSE && p.file.ends_with(MANIFEST_FILE))
                    .count();
                if unreadable > 0 {
                    problem.push_str(&format!(
                        "; {unreadable} manifest.toml file(s) could not be read for aliases, see `lunar vendor check`"
                    ));
                }
                problems.push(problem);
            }
        }
        if problems.is_empty() {
            Ok(resolved)
        } else {
            Err(ConfigError::many(problems).with_hint(
                "choose feature IDs present in the vendor source and check unreadable manifests",
            ))
        }
    }

    /// Up to three IDs close to `name`: by edit distance to the whole ID or
    /// to its last segment. An ID whose last segment equals the last segment
    /// of a nested `name` also counts as close, so a feature that moved to
    /// another directory (`mm/lb` to `oems/xiaomi/mm/lb`) is suggested.
    fn closest(&self, name: &str) -> Vec<String> {
        let limit = (name.len() / 3).max(2);
        let name_last = name
            .contains('/')
            .then(|| name.rsplit('/').next().unwrap_or(name));
        let mut scored: Vec<(usize, &String)> = self
            .features
            .keys()
            .chain(self.aliases.keys())
            .filter_map(|id| {
                let last = id.rsplit('/').next().unwrap_or(id);
                let mut distance = distance(name, id).min(distance(name, last));
                if name_last == Some(last) {
                    distance = distance.min(1);
                }
                (distance <= limit).then_some((distance, id))
            })
            .collect();
        scored.sort();
        scored
            .into_iter()
            .take(3)
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// The error-level problems that belong to any of `ids`.
    pub fn errors_of<'a>(&'a self, ids: &'a [String]) -> impl Iterator<Item = &'a Problem> + 'a {
        self.problems
            .iter()
            .filter(move |p| p.is_error() && p.feature.as_ref().is_some_and(|f| ids.contains(f)))
    }
}

/// The directories of `vendors` whose `allow/` holds files: the root
/// vendor's when `root_allow` (the indexed `paths` leave out the top-level
/// `allow/`), a member's when `paths` has a file below `<dir>/allow/`. A
/// repository without `vendor.toml` is the root vendor alone.
fn allow_dirs(vendors: &[IndexedVendor], paths: &[String], root_allow: bool) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    if root_allow {
        dirs.push(String::new());
    }
    for vendor in vendors.iter().filter(|v| !v.dir.is_empty()) {
        let prefix = format!("{}/{}/", vendor.dir, crate::allow::ALLOW_DIR);
        if paths.iter().any(|path| path.starts_with(&prefix)) {
            dirs.push(vendor.dir.clone());
        }
    }
    dirs
}

fn top(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

/// Whether `path` is strictly below directory `dir`.
fn below(path: &str, dir: &str) -> bool {
    path.len() > dir.len() + 1 && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

fn covers(namespace: &str, id: &str) -> bool {
    namespace.is_empty() || namespace == id || below(id, namespace)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Target<'a> {
    Found,
    Absent(&'a AbsentVendor),
    Unknown,
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = if ca == *cb {
                previous
            } else {
                1 + previous.min(row[j]).min(current)
            };
            previous = current;
        }
    }
    row[b.len()]
}

fn walk(
    root: &Path,
    relative: &str,
    vendor: Option<&VendorManifest>,
    out: &mut Vec<String>,
) -> Result<()> {
    let dir = root.join(relative);
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("cannot read {}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if relative.is_empty() && is_skipped(vendor, &name) {
            continue;
        }
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if entry.file_type()?.is_dir() {
            walk(root, &path, vendor, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// The `plugin.toml` paths of the vendors' plugin directories that
/// `exists` says the source has.
fn plugin_manifests(vendors: &[IndexedVendor], exists: impl Fn(&str) -> bool) -> Vec<String> {
    crate::build::vendor_manifest::plugin_dirs(vendors)
        .into_iter()
        .map(|(_, path)| format!("{path}/{}", crate::plugin::MANIFEST_FILE))
        .filter(|file| exists(file))
        .collect()
}

/// Only `data` and `hooks` of a plugin.toml: the index reads no more of
/// it, and the plugin's own checks report a file that does not parse.
#[derive(Deserialize)]
struct PluginData {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: Vec<String>,
    #[serde(default)]
    hooks: Vec<String>,
}

/// The vendors whose roots hold the data of a plugin of vendor `owner`:
/// the owner and every vendor that requires it directly.
pub fn scope_vendors<'a>(vendors: &'a [IndexedVendor], owner: &str) -> Vec<&'a IndexedVendor> {
    vendors
        .iter()
        .filter(|v| v.id() == owner || v.manifest.required().any(|id| id == owner))
        .collect()
}

/// The path of `name` at the root of `vendor`.
pub fn vendor_path(vendor: &IndexedVendor, name: &str) -> String {
    if vendor.dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{name}", vendor.dir)
    }
}

/// The data directories of the vendors' plugins, from the texts of their
/// plugin.toml files by path.
fn data_dirs(vendors: &[IndexedVendor], texts: &BTreeMap<String, Vec<u8>>) -> Vec<DataDir> {
    let mut out: Vec<DataDir> = Vec::new();
    for (owner, path) in crate::build::vendor_manifest::plugin_dirs(vendors) {
        let file = format!("{path}/{}", crate::plugin::MANIFEST_FILE);
        let Some(parsed) = texts
            .get(&file)
            .and_then(|bytes| toml::from_str::<PluginData>(&String::from_utf8_lossy(bytes)).ok())
        else {
            continue;
        };
        for name in parsed
            .data
            .iter()
            .filter(|n| crate::plugin::hook::valid_data_name(n))
        {
            for vendor in scope_vendors(vendors, owner.id()) {
                out.push(DataDir {
                    plugin: parsed.name.clone(),
                    owner: owner.id().to_string(),
                    vendor: vendor.id().to_string(),
                    name: name.clone(),
                    dir: vendor_path(vendor, name),
                });
            }
        }
    }
    out
}

/// The declared plugins of `vendors` with the bytes of their plugin.toml
/// (`texts`, by path) and its `hooks`: every declared plugin counts,
/// whether or not the project's plugins shadow it later.
fn indexed_plugins(
    vendors: &[IndexedVendor],
    texts: BTreeMap<String, Vec<u8>>,
) -> Vec<IndexedPlugin> {
    crate::build::vendor_manifest::plugin_dirs(vendors)
        .into_iter()
        .map(|(owner, path)| {
            let file = format!("{path}/{}", crate::plugin::MANIFEST_FILE);
            let bytes = texts.get(&file).cloned();
            let hooks = bytes
                .as_ref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| toml::from_str::<PluginData>(text).ok())
                .map(|parsed| parsed.hooks)
                .unwrap_or_default();
            IndexedPlugin {
                vendor: owner.id().to_string(),
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                path: path.to_string(),
                bytes,
                hooks,
            }
        })
        .collect()
}

/// `paths` without the files of the data directories `data`, and an
/// `E-VENDOR` problem for each data directory that is or holds a feature
/// directory, which keeps its files.
fn without_data(paths: Vec<String>, data: &[DataDir]) -> (Vec<String>, Vec<Problem>) {
    let mut problems = Vec::new();
    let mut colliding = BTreeSet::new();
    for d in data {
        let feature = paths.iter().find_map(|p| {
            let (dir, name) = p.rsplit_once('/')?;
            (name == MANIFEST_FILE && (dir == d.dir || below(dir, &d.dir))).then_some(dir)
        });
        if let Some(feature) = feature
            && colliding.insert(d.dir.clone())
        {
            problems.push(Problem::new(
                codes::E_VENDOR,
                Some(feature),
                format!("{feature}/{MANIFEST_FILE}"),
                format!(
                    "{}/ is a data directory of plugin {} (vendor {}) and holds the feature {feature}; a data directory holds no features: rename the data directory or move the feature",
                    d.dir, d.plugin, d.owner
                ),
            ));
        }
    }
    let kept = paths
        .into_iter()
        .filter(|p| {
            !data
                .iter()
                .any(|d| !colliding.contains(&d.dir) && below(p, &d.dir))
        })
        .collect();
    (kept, problems)
}

/// The `vendor.toml` paths of the members `vendor` lists that `paths` holds.
fn member_files(vendor: Option<&VendorManifest>, paths: &[String]) -> Vec<String> {
    vendor
        .map(|v| {
            v.members
                .iter()
                .map(|dir| member_file(dir))
                .filter(|file| paths.contains(file))
                .collect()
        })
        .unwrap_or_default()
}

/// Member directories that are features or lie inside one.
pub(crate) fn member_layout_problems(
    vendors: &[IndexedVendor],
    features: &BTreeMap<String, IndexedFeature>,
) -> Vec<Problem> {
    let mut out = Vec::new();
    for vendor in vendors.iter().filter(|v| !v.dir.is_empty()) {
        if let Some(feature) = features
            .keys()
            .find(|f| **f == vendor.dir || below(&vendor.dir, f))
        {
            out.push(Problem::new(
                codes::E_VENDOR_NS,
                None,
                VENDOR_FILE,
                format!(
                    "members entry {} is the feature {feature} or lies inside it; a member directory holds features",
                    vendor.dir
                ),
            ));
        }
    }
    out
}

/// The error for vendor problems that stop an index; the code follows the
/// first problem.
/// The error of a data directory listing that lunar does not read.
fn listing_error(message: String) -> anyhow::Error {
    ConfigError::new(message)
        .with_code("config.invalid")
        .with_hint("keep a plugin's data directories to regular TOML files with UTF-8 names")
        .with_next("lunar vendor check")
        .into()
}

pub(crate) fn vendor_error(problems: Vec<Problem>) -> anyhow::Error {
    let (code, hint) = match problems.first().map(|p| p.code) {
        Some(codes::E_VENDOR_NS) => (
            "vendor.namespace_conflict",
            "make each member's namespace its directory and list every member vendor.toml in members (docs/en/spec/vendor.md)",
        ),
        Some(codes::E_VENDOR_DEP) => (
            "vendor.dependency_invalid",
            "load the required vendors and check optional namespaces and dependency cycles (docs/en/spec/vendor.md)",
        ),
        Some(codes::E_REL) => (
            "vendor.manifest_invalid",
            "give each alias a name that no feature and no alias of another repository with features has (docs/en/spec/vendor.md)",
        ),
        _ => (
            "vendor.manifest_invalid",
            "fix the vendor.toml files of the vendor repository (docs/en/spec/vendor.md)",
        ),
    };
    ConfigError::many(problems.iter().map(ToString::to_string).collect())
        .with_code(code)
        .with_hint(hint)
        .with_next("lunar vendor check")
        .into()
}

/// Parses the `vendor.toml` of an indexed repository. A broken file stops
/// the index: the directories it skips cannot be trusted.
pub(crate) fn parse_vendor_manifest(bytes: &[u8]) -> Result<VendorManifest> {
    let text = String::from_utf8_lossy(bytes);
    VendorManifest::parse(&text).map_err(|problems| {
        ConfigError::many(
            problems
                .into_iter()
                .map(|p| format!("{VENDOR_FILE}: {p}"))
                .collect(),
        )
        .with_at(crate::infra::error::location(VENDOR_FILE, None, None))
        .with_code("vendor.manifest_invalid")
        .with_hint("fix vendor.toml at the vendor repository root (docs/en/spec/vendor.md)")
        .with_next("lunar vendor check")
        .into()
    })
}

/// Reads `paths` (vendor.toml and plugin.toml files, and other files of a
/// plugin) of the working tree `dir` through directories only: a link or
/// a special file on the path is an error, and so is a file over
/// [`crate::plugin::vendor::TREE_FILE_LIMIT`]. With `optional`, a path that
/// is not there is left out.
pub(crate) fn read_declarations(
    dir: &Path,
    paths: &[String],
    optional: bool,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    for path in paths {
        match crate::plugin::tree::read_below(
            dir,
            Path::new(path),
            crate::plugin::vendor::TREE_FILE_LIMIT,
        ) {
            Ok(bytes) => {
                out.insert(path.clone(), bytes);
            }
            Err(err) if optional && err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "cannot read {}; lunar reads the vendor.toml and plugin.toml files of a vendor working tree only through directories, never through a link or a special file",
                    dir.join(path).display()
                )));
            }
        }
    }
    Ok(out)
}

/// The plugin.toml files `paths` of the working tree `dir` that can be
/// read through directories only ([`read_declarations`]): one that is
/// not there, or that a link or a special file stands in the way of, is
/// left out of the snapshot and never read through the link; reading the
/// plugin in place reports why (`plugin.not_locked`).
fn read_plugin_manifests(dir: &Path, paths: &[String]) -> BTreeMap<String, Vec<u8>> {
    paths
        .iter()
        .filter_map(|path| {
            crate::plugin::tree::read_below(
                dir,
                Path::new(path),
                crate::plugin::vendor::TREE_FILE_LIMIT,
            )
            .ok()
            .map(|bytes| (path.clone(), bytes))
        })
        .collect()
}

fn read_dir_files(dir: &Path, paths: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
    paths
        .iter()
        .map(|path| {
            fs::read(dir.join(path))
                .map(|bytes| (path.clone(), bytes))
                .with_context(|| format!("cannot read {}", dir.join(path).display()))
        })
        .collect()
}

/// Reads `paths` of `commit` with one `git cat-file --batch`. `repo` may be
/// a bare repository.
pub(crate) fn cat_files(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    paths: &[String],
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_commit_files(tmp, repo, commit, paths, false)
}

/// [`cat_files`], leaving out a path the commit does not have.
pub(crate) fn cat_files_if_present(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    paths: &[String],
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_commit_files(tmp, repo, commit, paths, true)
}

/// [`cat_files`]; with `skip_missing`, a path the commit does not have is
/// left out instead of being an error.
fn read_commit_files(
    tmp: &Path,
    repo: &Path,
    commit: &str,
    paths: &[String],
    skip_missing: bool,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    if paths.is_empty() {
        return Ok(files);
    }
    let input: String = paths
        .iter()
        .map(|path| format!("{commit}:{path}\0"))
        .collect();
    let mut child = git::locked_command(tmp, repo, &["cat-file", "--batch", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let mut stdin = child.stdin.take().context("cannot write to git cat-file")?;
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child
        .wait_with_output()
        .context("cannot run git cat-file")?;
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("cannot write to git cat-file"))?;
    if !output.status.success() {
        bail!(
            "git cat-file failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written.context("cannot write to git cat-file")?;
    let out = output.stdout;
    let mut pos = 0;
    for path in paths {
        let missing = format!("{commit}:{path} missing\n");
        if skip_missing && out[pos..].starts_with(missing.as_bytes()) {
            pos += missing.len();
            continue;
        }
        let end = out[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .context("git cat-file output ended early")?;
        let header = String::from_utf8_lossy(&out[pos..end]).into_owned();
        pos = end + 1;
        let fields: Vec<&str> = header.split(' ').collect();
        let size = match fields.as_slice() {
            [_, "blob", size] => size
                .parse::<usize>()
                .with_context(|| format!("unexpected git cat-file header {header:?}"))?,
            _ => bail!("cannot read {path} from vendor commit {commit}: {header}"),
        };
        if out.len() < pos + size + 1 {
            bail!("git cat-file output ended early");
        }
        files.insert(path.clone(), out[pos..pos + size].to_vec());
        pos += size + 1;
    }
    Ok(files)
}

/// A root vendor `lunar` and the members `(id, namespace, requires)`, as
/// [`VendorIndex::vendors`] holds them, for tests of the rules that follow
/// the vendor that owns a feature.
#[cfg(test)]
pub(crate) fn test_vendors(members: &[(&str, &str, &[&str])]) -> Vec<IndexedVendor> {
    let manifest = |id: &str, namespace: &str, requires: &[&str]| {
        let text = format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = {requires:?}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        );
        VendorManifest::parse(&text).unwrap()
    };
    let mut vendors = vec![IndexedVendor {
        dir: String::new(),
        member_of: None,
        manifest: manifest(LUNAR_VENDOR, "", &[]),
    }];
    vendors.extend(
        members
            .iter()
            .map(|(id, namespace, requires)| IndexedVendor {
                dir: namespace.to_string(),
                member_of: Some(LUNAR_VENDOR.to_string()),
                manifest: manifest(id, namespace, requires),
            }),
    );
    vendors
}

/// `index` (its vendors those of lunar's repository) with the vendors of
/// another repository with features added: its root vendor `id` with
/// namespace `namespace` and the members `(id, namespace, requires)`,
/// each in its own part, as [`VendorIndex::compose`] holds them.
#[cfg(test)]
pub(crate) fn test_add_repository(
    index: &mut VendorIndex,
    id: &str,
    namespace: &str,
    members: &[(&str, &str, &[&str])],
) {
    let manifest = |id: &str, namespace: &str, requires: &[&str]| {
        let text = format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = {requires:?}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        );
        VendorManifest::parse(&text).unwrap()
    };
    if index.parts.is_empty() {
        index.parts.push(RepoPart {
            repo: LUNAR_VENDOR.to_string(),
            vendors: index.vendors.iter().map(|v| v.id().to_string()).collect(),
            ..RepoPart::default()
        });
    }
    let mut vendors = vec![IndexedVendor {
        dir: String::new(),
        member_of: None,
        manifest: manifest(id, namespace, &[LUNAR_VENDOR]),
    }];
    vendors.extend(
        members
            .iter()
            .map(|(member, namespace, requires)| IndexedVendor {
                dir: namespace.to_string(),
                member_of: Some(id.to_string()),
                manifest: manifest(member, namespace, requires),
            }),
    );
    index.parts.push(RepoPart {
        repo: id.to_string(),
        namespace: namespace.to_string(),
        vendors: vendors.iter().map(|v| v.id().to_string()).collect(),
        ..RepoPart::default()
    });
    index.vendors.extend(vendors);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(files: &[(&str, &str)]) -> VendorIndex {
        let paths: Vec<String> = files.iter().map(|(p, _)| p.to_string()).collect();
        let has_include = paths.iter().any(|p| p.starts_with("include/"));
        let paths = paths
            .into_iter()
            .filter(|p| !is_skipped(None, top(p)))
            .collect();
        VendorIndex::build(paths, has_include, Vec::new(), &mut |wanted| {
            Ok(wanted
                .iter()
                .map(|w| {
                    let text = files.iter().find(|(p, _)| p == w).unwrap().1;
                    (w.clone(), text.as_bytes().to_vec())
                })
                .collect())
        })
        .unwrap()
    }

    #[test]
    fn hardware_drivers_and_tests_follow_the_namespace_of_their_vendor() {
        let index = VendorIndex {
            vendors: test_vendors(&[("lunar-acme", "brands/acme", &["lunar"])]),
            ..Default::default()
        };
        assert_eq!(index.local_id("brands/acme/sched/x"), "sched/x");
        assert_eq!(
            index.local_id("brands/acmex/sched/x"),
            "brands/acmex/sched/x"
        );
        assert_eq!(index.local_id("sched/x"), "sched/x");
        assert_eq!(index.hw_dir("hw/tof"), Some("hw"));
        assert_eq!(index.hw_dir("brands/acme/hw/panel"), Some("brands/acme/hw"));
        assert_eq!(index.hw_dir("brands/acme/drivers/gpio/panel"), None);
        assert_eq!(index.hw_dir("drivers/hw/x"), None);
        assert_eq!(index.hw_dir("hw"), None);
        assert_eq!(index.hw_dir("brands/acme/hw"), None);
        // The directory name of a member is not special for the root vendor.
        assert_eq!(index.hw_dir("oems/other/hw/panel"), None);
        assert!(index.is_test("tests/sched/harness"));
        assert!(index.is_test("brands/acme/tests/sched/harness"));
        assert!(!index.is_test("oems/other/tests/sched/harness"));
        assert!(!index.is_test("brands/acme/sched/tests"));
        // Without vendor.toml there is only the root vendor.
        let plain = VendorIndex::default();
        assert_eq!(plain.hw_dir("brands/acme/hw/panel"), None);
        assert!(!plain.is_test("brands/acme/tests/x"));
    }

    #[test]
    fn the_menu_takes_the_name_of_the_root_vendor() {
        assert_eq!(VendorIndex::default().menu_title(), LUNAR_VENDOR);
        let root = VendorManifest::parse(
            "schema = 1\nid = \"acme\"\nname = \"Acme \\\"OS\\\" Kernel\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        )
        .unwrap();
        let index = VendorIndex {
            vendor: Some(root),
            ..Default::default()
        };
        assert_eq!(index.menu_title(), "Acme \"OS\" Kernel");
        let kconfig = crate::build::feature::generate_kconfig(&index.menu(), &["a"]);
        assert!(
            kconfig.contains("\nmenu \"Acme \\\"OS\\\" Kernel\"\n"),
            "{kconfig}"
        );
    }

    fn codes_of(index: &VendorIndex) -> Vec<(&'static str, String)> {
        index
            .problems
            .iter()
            .map(|p| (p.code, p.file.clone()))
            .collect()
    }

    #[test]
    fn edit_distance() {
        assert_eq!(distance("info", "info"), 0);
        assert_eq!(distance("lunar_inf", "lunar_info"), 1);
        assert_eq!(distance("abc", "xyz"), 3);
        assert_eq!(distance("", "ab"), 2);
    }

    #[test]
    fn target_prefers_ids_aliases_and_longest_namespaces() {
        let mut index = index(&[("oems/beta/real/manifest.toml", "")]);
        index
            .aliases
            .insert("oems/beta/alias".into(), vec!["oems/beta/real".into()]);
        index.vendors = test_vendors(&[("lunar-acme", "oems/beta/acme", &[])]);
        index.absent = vec![AbsentVendor {
            id: "lunar-beta".into(),
            namespace: "oems/beta".into(),
            declared_by: vec!["lunar".into()],
        }];
        for id in ["oems/beta/real", "oems/beta/alias"] {
            assert_eq!(index.target(id), Target::Found);
        }
        for id in ["oems/beta", "oems/beta/x"] {
            assert_eq!(index.target(id), Target::Absent(&index.absent[0]));
        }
        for id in ["unknown", "oems/betax", "oems/beta/acme/x"] {
            assert_eq!(index.target(id), Target::Unknown);
        }
        index.absent[0].namespace.clear();
        assert!(covers("", "unknown"));
        assert_eq!(index.target("unknown"), Target::Unknown);
        index.vendors.clear();
        assert_eq!(index.target("unknown"), Target::Absent(&index.absent[0]));
    }

    #[test]
    fn absent_symbol_vendor_needs_the_longest_prefix() {
        let mut index = index(&[]);
        index.vendors = test_vendors(&[("lunar-acme", "oems/acme", &[])]);
        assert_eq!(index.absent_symbol_vendor("LUNAR_BETA_X"), None);
        index.absent = vec![AbsentVendor {
            id: "lunar-beta".into(),
            namespace: "oems/beta".into(),
            declared_by: vec!["lunar-acme".into()],
        }];
        assert_eq!(
            index.absent_symbol_vendor("LUNAR_BETA_X"),
            Some(&index.absent[0])
        );
        for symbol in ["LUNAR_BETA_", "LUNAR_ACME_X", "LUNAR_X", "OTHER_X"] {
            assert_eq!(index.absent_symbol_vendor(symbol), None, "{symbol}");
        }
        index.vendors = test_vendors(&[("lunar-beta-x", "oems/betax", &[])]);
        assert_eq!(index.absent_symbol_vendor("LUNAR_BETA_X_Y"), None);
    }

    #[test]
    fn below_needs_a_separator() {
        assert!(below("a/b", "a") && below("a/b/c", "a/b"));
        assert!(!below("ab", "a") && !below("a", "a") && !below("ab/c", "a"));
    }

    #[test]
    fn layout_problems_are_recorded_not_fatal() {
        let index = index(&[
            ("core/info/manifest.toml", "aliases = [\"lunar_info\"]\n"),
            ("core/info/sub/manifest.toml", ""),
            ("core/info/subsystem.toml", ""),
            ("core/subsystem.toml", "title = \"Core\"\n"),
            ("subsystem.toml", ""),
            ("Bad/x/manifest.toml", ""),
            ("a/b/c/d/e/f/g/manifest.toml", ""),
            ("broken/manifest.toml", "aliases = [\n"),
            ("include/lunar/x.h", ""),
        ]);
        assert_eq!(
            index.features.keys().collect::<Vec<_>>(),
            ["broken", "core/info"]
        );
        assert!(index.has_include);
        assert_eq!(index.subsystems.keys().collect::<Vec<_>>(), ["core"]);
        let found = codes_of(&index);
        for (code, file) in [
            (codes::E_LAYOUT, "core/info/sub/manifest.toml"),
            (codes::E_LAYOUT, "core/info/subsystem.toml"),
            (codes::E_LAYOUT, "subsystem.toml"),
            (codes::E_LAYOUT, "Bad/x/manifest.toml"),
            (codes::E_LAYOUT, "a/b/c/d/e/f/g/manifest.toml"),
            (codes::E_PARSE, "broken/manifest.toml"),
        ] {
            assert!(
                found.contains(&(code, file.to_string())),
                "{code} {file}: {found:?}"
            );
        }
        assert_eq!(found.len(), 6, "{found:?}");
        let broken = index
            .problems
            .iter()
            .find(|p| p.file == "broken/manifest.toml")
            .unwrap();
        assert_eq!(broken.feature.as_deref(), Some("broken"));
        assert!(broken.line.is_some());
        let nested = index
            .problems
            .iter()
            .find(|p| p.file == "core/info/sub/manifest.toml")
            .unwrap();
        assert_eq!(nested.feature.as_deref(), Some("core/info"));
        let ids = vec!["core/info".to_string()];
        assert_eq!(index.errors_of(&ids).count(), 2);
        assert_eq!(index.aliases["lunar_info"], ["core/info"]);
    }

    #[test]
    fn relocated_features_resolve_their_nested_old_ids() {
        let index = index(&[
            (
                "tests/rust/vh/manifest.toml",
                "aliases = [\"samples/rust/lunar_vh\"]\n",
            ),
            (
                "tests/compare/mm/reclaim_harness/manifest.toml",
                "aliases = [\"samples/mm/reclaim_harness\"]\n",
            ),
        ]);
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        for (old, new) in [
            ("samples/rust/lunar_vh", "tests/rust/vh"),
            (
                "samples/mm/reclaim_harness",
                "tests/compare/mm/reclaim_harness",
            ),
        ] {
            assert_eq!(index.ids_of(old), Some(vec![new.to_string()]));
            let resolved = index.resolve(&[old.to_string()]).unwrap();
            assert_eq!(resolved.ids(), [new]);
            assert!(resolved.names[0].is_alias());
            assert_eq!(resolved.warnings.len(), 1);
            assert!(!index.resolve(&[new.to_string()]).unwrap().names[0].is_alias());
        }
    }

    #[test]
    fn unknown_ids_suggest_features_that_moved_to_another_directory() {
        let index = index(&[
            ("oems/xiaomi/mm/lb/manifest.toml", ""),
            ("oems/xiaomi/sched/task_hint/manifest.toml", ""),
            ("oems/xiaomi/debug/demo_stats/manifest.toml", ""),
            ("oems/xiaomi/fs/demo_stats/manifest.toml", ""),
            ("core/info/manifest.toml", ""),
        ]);
        for (old, suggested) in [
            ("mm/lb", "oems/xiaomi/mm/lb"),
            (
                "kernel/sched/xiaomi/task_hint",
                "oems/xiaomi/sched/task_hint",
            ),
            (
                "fs/f2fs/demo_stats",
                "oems/xiaomi/debug/demo_stats, oems/xiaomi/fs/demo_stats",
            ),
        ] {
            let error = index.resolve(&[old.to_string()]).unwrap_err().to_string();
            assert!(
                error.contains(&format!(
                    "feature {old} does not exist in the vendor source (did you mean {suggested}?)"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn features_keep_their_texts_and_paths() {
        let index = index(&[
            ("mm/x/manifest.toml", "m"),
            ("mm/x/config.toml", "c"),
            ("mm/x/x.c", ""),
            ("mm/x/patches/a.patch", ""),
            ("mm/xy/manifest.toml", "aliases = []"),
        ]);
        let x = &index.features["mm/x"];
        assert_eq!(
            x.texts.keys().collect::<Vec<_>>(),
            [CONFIG_FILE, MANIFEST_FILE]
        );
        assert_eq!(
            x.paths,
            ["config.toml", "manifest.toml", "patches/a.patch", "x.c"]
        );
        assert_eq!(index.features["mm/xy"].paths, ["manifest.toml"]);
        assert!(!index.has_include);
    }

    /// Writes `files` (path, text) below a new directory `root`.
    fn tree(root: &Path, files: &[(&str, &str)]) {
        let _ = fs::remove_dir_all(root);
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    fn vendor_toml(id: &str, namespace: &str, rest: &str) -> String {
        format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"public\"\nbranches = [\"*\"]\n{rest}license = {{ spdx = \"GPL-2.0-only\" }}\n"
        )
    }

    /// lunar's tree (root `lunar`, member `lunar-oem` at `oems/oem`) and
    /// acme's (root `acme` with namespace `acme`, member `acme-oem` at
    /// `acme/oem`), each with features, a header and a file at its root;
    /// `acme_extra` adds files to acme's.
    fn two_trees(name: &str, acme_extra: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("lunar-index-{name}-{}", std::process::id()));
        let lunar = base.join("lunar");
        let acme = base.join("acme");
        tree(
            &lunar,
            &[
                (
                    "vendor.toml",
                    &vendor_toml("lunar", "", "members = [\"oems/oem\"]\n"),
                ),
                (
                    "oems/oem/vendor.toml",
                    &vendor_toml("lunar-oem", "oems/oem", "requires = [\"lunar\"]\n"),
                ),
                ("sched/x/manifest.toml", "aliases = [\"old/x\"]\n"),
                ("oems/oem/sched/y/manifest.toml", ""),
                ("include/lunar/l.h", "lunar header"),
                ("README", "lunar readme"),
            ],
        );
        let mut files: Vec<(&str, String)> = vec![
            (
                "vendor.toml",
                vendor_toml(
                    "acme",
                    "acme",
                    "members = [\"acme/oem\"]\nrequires = [\"lunar\"]\n",
                ),
            ),
            (
                "acme/oem/vendor.toml",
                vendor_toml("acme-oem", "acme/oem", "requires = [\"acme\"]\n"),
            ),
            (
                "acme/drv/x/manifest.toml",
                "aliases = [\"acme/old_x\"]\n".to_string(),
            ),
            ("acme/oem/drv/z/manifest.toml", String::new()),
            ("acme/notes.txt", "acme notes".to_string()),
            ("include/acme/a.h", "acme header".to_string()),
            ("README", "acme readme".to_string()),
        ];
        files.extend(acme_extra.iter().map(|(p, t)| (*p, t.to_string())));
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        tree(&acme, &files);
        (lunar, acme)
    }

    fn composed(lunar: &Path, acme: &Path) -> std::result::Result<VendorIndex, Vec<Problem>> {
        VendorIndex::compose(vec![
            VendorIndex::part_from_dir(lunar).unwrap(),
            VendorIndex::part_from_dir(acme).unwrap(),
        ])
        .unwrap()
    }

    #[test]
    fn reads_go_to_the_repository_that_owns_the_path() {
        let (lunar, acme) = two_trees("routing", &[]);
        let index = composed(&lunar, &acme).unwrap();
        let wanted: Vec<String> = [
            "sched/x/manifest.toml",
            "acme/drv/x/manifest.toml",
            "include/acme/a.h",
            "include/lunar/l.h",
            "README",
        ]
        .map(String::from)
        .to_vec();
        let read = index.read_files(&wanted).unwrap();
        let text = |path: &str| String::from_utf8(read[path].clone()).unwrap();
        assert_eq!(text("sched/x/manifest.toml"), "aliases = [\"old/x\"]\n");
        assert_eq!(
            text("acme/drv/x/manifest.toml"),
            "aliases = [\"acme/old_x\"]\n"
        );
        assert_eq!(text("include/acme/a.h"), "acme header");
        assert_eq!(text("include/lunar/l.h"), "lunar header");
        // A file at the root of another repository is never reached: the
        // root belongs to lunar's.
        assert_eq!(text("README"), "lunar readme");
        let vendor = index.read_files(&["vendor.toml".to_string()]).unwrap();
        assert!(String::from_utf8_lossy(&vendor["vendor.toml"]).contains("id = \"lunar\""));
        let present = index
            .read_files_if_present(&["acme/missing".to_string(), "include/acme/a.h".to_string()])
            .unwrap();
        assert_eq!(present.keys().collect::<Vec<_>>(), ["include/acme/a.h"]);
        assert_eq!(index.list_dir("acme").unwrap(), ["acme/notes.txt"]);
        assert_eq!(
            index.list_dir("include/acme").unwrap(),
            ["include/acme/a.h"]
        );
        assert_eq!(
            index.list_dir("include/lunar").unwrap(),
            ["include/lunar/l.h"]
        );
        let listed = index
            .read_listed(&["acme/notes.txt".to_string(), "README".to_string()], 100)
            .unwrap();
        assert_eq!(listed["acme/notes.txt"], b"acme notes");
        assert_eq!(listed["README"], b"lunar readme");
        for (path, repo) in [
            ("acme/drv/x", "acme"),
            ("acme", "acme"),
            ("include/acme/a.h", "acme"),
            ("include/acme", "acme"),
            ("include/acmex/a.h", "lunar"),
            ("acmex/y", "lunar"),
            ("sched/x", "lunar"),
            ("vendor.toml", "lunar"),
        ] {
            assert_eq!(index.repository_of(path), repo, "{path}");
        }
        assert_eq!(index.dir(), Some(lunar.as_path()));
        // The other repository's checkout alone is its only part, which
        // owns every path.
        let dir = acme.with_file_name("alone");
        tree(
            &dir,
            &[
                ("vendor.toml", &vendor_toml("acme", "acme", "")),
                ("acme/drv/x/manifest.toml", ""),
                ("README", "acme readme"),
            ],
        );
        let alone = VendorIndex::from_dir(&dir).unwrap();
        assert_eq!(alone.parts().len(), 1);
        assert_eq!(alone.dir(), Some(dir.as_path()));
        let read = alone.read_files(&["README".to_string()]).unwrap();
        assert_eq!(read["README"], b"acme readme");
        assert!(!alone.is_main_repository("acme"));
    }

    #[test]
    fn the_vendors_of_another_repository_own_its_namespace() {
        let (lunar, acme) = two_trees("ownership", &[]);
        let index = composed(&lunar, &acme).unwrap();
        for (id, vendor, local) in [
            ("acme/drv/x", "acme", "drv/x"),
            ("acme/oem/drv/z", "acme-oem", "drv/z"),
            ("sched/x", "lunar", "sched/x"),
            ("oems/oem/sched/y", "lunar-oem", "sched/y"),
        ] {
            assert_eq!(index.vendor_of(id), vendor, "{id}");
            assert_eq!(index.local_id(id), local, "{id}");
            assert_eq!(index.target(id), Target::Found, "{id}");
        }
        assert_eq!(index.target("acme/nope"), Target::Unknown);
        assert_eq!(index.hw_dir("acme/hw/panel"), Some("acme/hw"));
        assert!(index.is_test("acme/oem/tests/t"));
        assert!(!index.is_main_repository("acme"));
        assert!(!index.is_main_repository("acme-oem"));
        assert!(index.is_main_repository("lunar-oem"));
        // A vendor without features is no vendor of another repository.
        assert!(index.is_main_repository("extras"));
    }

    #[test]
    fn composing_merges_the_repositories() {
        let (lunar, acme) = two_trees(
            "merge",
            &[("acme/drv/w/manifest.toml", "aliases = [\"acme/new\"]\n")],
        );
        let index = composed(&lunar, &acme).unwrap();
        assert_eq!(
            index.features.keys().collect::<Vec<_>>(),
            [
                "acme/drv/w",
                "acme/drv/x",
                "acme/oem/drv/z",
                "oems/oem/sched/y",
                "sched/x"
            ]
        );
        let vendors: Vec<&str> = index.vendors.iter().map(IndexedVendor::id).collect();
        assert_eq!(vendors, ["lunar", "lunar-oem", "acme", "acme-oem"]);
        let repos: Vec<&str> = index.parts().iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["lunar", "acme"]);
        assert_eq!(index.parts()[1].namespace, "acme");
        assert_eq!(index.vendor.as_ref().unwrap().id, "lunar");
        assert!(index.absent.is_empty());
        let resolved = index.resolve(&["acme/old_x".to_string()]).unwrap();
        assert_eq!(resolved.ids(), ["acme/drv/x"]);
        assert_eq!(index.aliases["old/x"], ["sched/x"]);
        assert_eq!(index.aliases["acme/new"], ["acme/drv/w"]);
    }

    #[test]
    fn the_include_directory_is_the_main_repository_s() {
        let (lunar, acme) = two_trees("include", &[]);
        assert!(composed(&lunar, &acme).unwrap().has_include);
        fs::remove_dir_all(lunar.join("include")).unwrap();
        // acme's include/acme is not staged from lunar's tree.
        assert!(!composed(&lunar, &acme).unwrap().has_include);
    }

    #[test]
    fn two_repositories_that_provide_one_capability_are_a_problem() {
        let provides = "[provides]\nbuild_info = {}\n";
        let (lunar, acme) = two_trees("providers", &[("acme/drv/w/manifest.toml", provides)]);
        fs::write(lunar.join("sched/x/manifest.toml"), provides).unwrap();
        // Each repository alone has one provider.
        assert!(VendorIndex::from_dir(&lunar).unwrap().problems.is_empty());
        let index = composed(&lunar, &acme).unwrap();
        let found: Vec<&str> = index
            .problems
            .iter()
            .filter(|p| p.code == codes::E_PROV)
            .map(|p| p.message.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "multiple features provide build_info: sched/x (vendor lunar), acme/drv/w (vendor acme)"
            ]
        );
    }

    #[test]
    fn a_repository_without_vendor_toml_does_not_compose() {
        let (lunar, acme) = two_trees("manifestless", &[]);
        fs::remove_file(lunar.join("vendor.toml")).unwrap();
        fs::remove_file(lunar.join("oems/oem/vendor.toml")).unwrap();
        // Alone, it indexes as before.
        VendorIndex::from_dir(&lunar).unwrap();
        let problems = composed(&lunar, &acme).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].code, codes::E_VENDOR);
        assert!(
            problems[0]
                .message
                .contains("repository lunar has no vendor.toml; with another repository with features, every repository with features has a root vendor.toml"),
            "{}",
            problems[0].message
        );
    }

    #[test]
    fn an_alias_conflict_across_repositories_stops_the_index() {
        // One alias in two repositories, and an alias that is a feature ID
        // of another repository: each would change what a name selects.
        let (lunar, acme) = two_trees(
            "alias-conflict",
            &[(
                "acme/drv/w/manifest.toml",
                "aliases = [\"sched/x\", \"old/x\"]\n",
            )],
        );
        let problems = composed(&lunar, &acme).unwrap_err();
        let rel: Vec<&str> = problems
            .iter()
            .filter(|p| p.code == codes::E_REL)
            .map(|p| p.message.as_str())
            .collect();
        assert_eq!(rel.len(), 2, "{rel:?}");
        assert!(
            rel.iter().any(|m| m.contains(
                "alias sched/x of repository acme is the ID of a feature of repository lunar"
            )),
            "{rel:?}"
        );
        assert!(
            rel.iter().any(|m| m
                .contains("alias old/x of repository acme is an alias of repository lunar too")),
            "{rel:?}"
        );
    }

    #[test]
    fn reads_of_one_repository_go_to_it_whatever_the_path() {
        let plugin = "name = \"p\"\nschema = 1\nversion = \"1\"\ndata = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n";
        let (lunar, acme) = two_trees(
            "by-repository",
            &[
                (
                    "vendor.toml",
                    &vendor_toml(
                        "acme",
                        "acme",
                        "members = [\"acme/oem\"]\nrequires = [\"lunar\"]\nplugins = [\"plugins/p\"]\n",
                    ),
                ),
                ("plugins/p/plugin.toml", plugin),
                ("lists/a.toml", "acme list"),
            ],
        );
        tree_add(
            &lunar,
            &[
                ("plugins/p/plugin.toml", "lunar's"),
                ("lists/a.toml", "lunar list"),
            ],
        );
        let index = composed(&lunar, &acme).unwrap();
        // The plugin of acme's root vendor at the root of acme's tree.
        let declared = index.declared_plugin("acme", "p").unwrap();
        assert_eq!(declared.path, "plugins/p");
        assert_eq!(declared.bytes.as_deref(), Some(plugin.as_bytes()));
        assert_eq!(index.repository_of_vendor("acme"), "acme");
        let file = ["plugins/p/plugin.toml".to_string()];
        assert_eq!(
            index.read_files_in("acme", &file).unwrap()[&file[0]],
            plugin.as_bytes()
        );
        assert_eq!(
            index.read_files_in("lunar", &file).unwrap()[&file[0]],
            b"lunar's"
        );
        // By path it would be lunar's.
        assert_eq!(index.read_files(&file).unwrap()[&file[0]], b"lunar's");
        assert_eq!(
            index
                .read_files_if_present_in("acme", &["lists/b.toml".to_string(), file[0].clone()])
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            [&file[0]]
        );
        assert_eq!(
            index.list_dir_in("acme", "lists").unwrap(),
            ["lists/a.toml"]
        );
        let listed = index
            .read_listed_in("acme", &["lists/a.toml".to_string()], 100)
            .unwrap();
        assert_eq!(listed["lists/a.toml"], b"acme list");
        assert_eq!(index.dir_of("acme"), Some(acme.as_path()));
        assert_eq!(index.dir_of("lunar"), Some(lunar.as_path()));
        assert_eq!(index.commit_of("acme"), None);
        assert!(index.read_files_in("nope", &file).is_err());
        // The owner of a path at the root of acme's tree is acme's root
        // vendor, not lunar's.
        assert_eq!(
            index.vendor_in("acme", "lists").map(|v| v.id()),
            Some("acme")
        );
        assert_eq!(
            index.vendor_in("acme", "acme/oem/lists").map(|v| v.id()),
            Some("acme-oem")
        );
        assert_eq!(
            index.vendor_in("lunar", "lists").map(|v| v.id()),
            Some("lunar")
        );
        assert_eq!(index.vendor_of("lists"), "lunar");
        // An index of one repository reads that one, whatever the name.
        let alone = VendorIndex::from_dir(&lunar).unwrap();
        assert_eq!(
            alone.read_files_in("other", &file).unwrap()[&file[0]],
            b"lunar's"
        );
        assert_eq!(alone.dir_of("other"), Some(lunar.as_path()));
        assert!(
            VendorIndex::default()
                .read_files_in("lunar", &file)
                .is_err()
        );
    }

    /// Adds `files` (path, text) to the tree `root`.
    fn tree_add(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn another_repository_stops_the_index_for_its_rules() {
        let (lunar, acme) = two_trees("outside", &[("drv/q/manifest.toml", "")]);
        let problems = composed(&lunar, &acme).unwrap_err();
        assert!(
            problems[0].message.contains("definition directory drv/q of repository acme is not below its root namespace acme/"),
            "{problems:?}"
        );
        // Without lunar's repository, acme's requires names no vendor.
        let alone = VendorIndex::from_dir_report(&acme).unwrap().unwrap_err();
        assert!(
            alone[0].message.contains("requires names vendor lunar"),
            "{alone:?}"
        );
    }

    #[test]
    fn one_repository_reports_its_vendor_problems_as_before() {
        let base =
            std::env::temp_dir().join(format!("lunar-index-identity-{}", std::process::id()));
        let root_text = vendor_toml(
            "lunar",
            "",
            "members = [\"oems/gone\"]\nrequires = [\"nope\"]\n",
        );
        tree(
            &base,
            &[("vendor.toml", &root_text), ("sched/x/manifest.toml", "")],
        );
        let problems = VendorIndex::from_dir_report(&base).unwrap().unwrap_err();
        let root = VendorManifest::parse(&root_text).unwrap();
        let expected = crate::build::vendor_manifest::vendor_set(
            Some(&root),
            &BTreeMap::new(),
            &["sched/x/manifest.toml".to_string()],
        )
        .problems;
        assert_eq!(problems, expected);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[1].message.contains("requires names vendor nope"),
            "{problems:?}"
        );
        let index = VendorIndex::from_dir(&lunar_only(&base)).unwrap();
        assert_eq!(index.parts().len(), 1);
        assert!(index.parts()[0].is_main());
        assert_eq!(index.repository_of("anything/at/all"), "lunar");
    }

    /// A tree at `base` without vendor.toml.
    fn lunar_only(base: &Path) -> PathBuf {
        let dir = base.join("plain");
        tree(&dir, &[("sched/x/manifest.toml", "")]);
        dir
    }
}
