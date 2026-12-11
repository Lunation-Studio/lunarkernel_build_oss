// SPDX-License-Identifier: Apache-2.0
//! The row of `derived/<id>.toml` for one fetched release: read from the
//! commit's `vendor.toml` files and `plugin.toml` files with lunar's own
//! parsers, as `lunar vendor lock` would read them, and, for a repository
//! with features, from the paths of the commit's files. Nothing is built
//! or run.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::build::compose::{plain_path, within};
use crate::build::facts::has_rust;
use crate::build::feature::MANIFEST_FILE as FEATURE_FILE;
use crate::build::index::{
    BUILD_FILE, CONFIG_FILE, INCLUDE_DIR, README_FILE, SUBSYSTEM_FILE, vendor_path,
};
use crate::build::modgroup::GROUP_FILE;
use crate::build::vendor_manifest::{
    IndexedVendor, RESERVED_TOP, VENDOR_FILE, VendorManifest, VendorSet, Visibility, member_file,
    plugin_dirs, resolve_with, vendor_set, vendors_of,
};
use crate::config::LUNAR_VENDOR;
use crate::plugin::api::Stage;
use crate::plugin::discover::check_named;
use crate::plugin::hook::valid_data_name;
use crate::plugin::{MANIFEST_FILE, Manifest};

use super::MAX_PLUGINS;
use super::fetch::{Fetched, Listed};
use super::format::{DerivedMember, DerivedPlugin, DerivedRelease, EntryKind, Kind};

/// The row for release `tag` of the entry `id`, or every reason the index
/// does not take the release.
pub(crate) fn derive(
    fetched: &Fetched,
    id: &str,
    tag: &str,
) -> Result<DerivedRelease, Vec<String>> {
    let root = read_vendor(fetched, VENDOR_FILE)?
        .ok_or_else(|| vec![format!("the commit has no {VENDOR_FILE} at its root")])?;
    let mut problems = Vec::new();
    if root.id != id {
        problems.push(format!(
            "{VENDOR_FILE}: id {:?} is not the ID of the entry, {id:?}",
            root.id
        ));
    }
    if root.visibility != Visibility::Public {
        problems.push(format!(
            "{VENDOR_FILE}: visibility is private; the index lists only public vendors"
        ));
    }
    let kind = if !root.has_features() {
        Kind::Plugins
    } else if root.namespace.starts_with("groups/") {
        problems.push(format!(
            "{VENDOR_FILE}: namespace {:?} is a vendor of a source repository, which the index does not take yet",
            root.namespace
        ));
        return Err(problems);
    } else {
        Kind::Features
    };
    if !problems.is_empty() {
        return Err(problems);
    }
    // A repository with features is judged by its tree too: the paths
    // alone, no file of a feature is read.
    let listed = match kind {
        Kind::Plugins => Vec::new(),
        Kind::Features => fetched.paths().map_err(|e| vec![e])?,
    };
    let skipped = skipped(&root);
    let indexed = indexed_paths(&skipped, &listed);
    let vendors = match kind {
        Kind::Plugins => vec![IndexedVendor {
            dir: String::new(),
            member_of: None,
            manifest: root.clone(),
        }],
        Kind::Features => feature_vendors(fetched, &root, &indexed)?,
    };
    // What the release shows: the root and its public members. The
    // tree is judged with every vendor, private members too: data
    // directories and member directories are theirs as well.
    let shown: Vec<IndexedVendor> = vendors
        .iter()
        .filter(|v| v.dir.is_empty() || v.manifest.visibility == Visibility::Public)
        .cloned()
        .collect();
    let mut plugins = Vec::new();
    // By plugin: whether a project's feature index sees its plugin.toml,
    // which it finds only outside the skipped top-level directories.
    let mut seen = Vec::new();
    for (vendor, path) in plugin_dirs(&shown) {
        let dir_name = path.rsplit('/').next().unwrap_or(path);
        let file = format!("{path}/{MANIFEST_FILE}");
        let Some(bytes) = fetched.read(&file).map_err(|e| vec![e])? else {
            problems.push(format!(
                "{}: plugins lists {path}, which has no {MANIFEST_FILE}",
                vendor.file()
            ));
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            problems.push(format!("{file}: the file is not UTF-8"));
            continue;
        };
        let manifest = match check_named(&PathBuf::from(path), dir_name, &text) {
            Ok(manifest) => manifest,
            Err(err) => {
                problems.push(format!("{err:#}"));
                continue;
            }
        };
        if kind == Kind::Plugins && manifest.hooks.contains(&Stage::Embed) {
            problems.push(format!(
                "{file}: plugin {} lists the embed hook, but a vendor without features has no kernel features to embed into",
                manifest.name
            ));
        }
        let owner = (!vendor.dir.is_empty()).then(|| vendor.id().to_string());
        plugins.push(plugin_row(&manifest, owner));
        seen.push(!skipped.contains(top(path)));
    }
    let mut names = BTreeSet::new();
    for plugin in &plugins {
        if !names.insert(plugin.name.as_str()) {
            problems.push(format!(
                "plugin {} is declared more than once in the release",
                plugin.name
            ));
        }
    }
    if plugins.len() > MAX_PLUGINS {
        problems.push(format!(
            "the release declares {} plugins; the index takes at most {MAX_PLUGINS}",
            plugins.len()
        ));
    }
    let mut rust = false;
    // Past the plugin limit the tree is not judged: the work of the data
    // directories grows with the number of plugins.
    if kind == Kind::Features && plugins.len() <= MAX_PLUGINS {
        problems.extend(odd_paths(&listed));
        let known: Vec<&DerivedPlugin> = plugins
            .iter()
            .zip(&seen)
            .filter(|(_, seen)| **seen)
            .map(|(plugin, _)| plugin)
            .collect();
        let tree = FeatureTree::new(&root, &indexed, &vendors, &known);
        problems.extend(tree.problems.iter().cloned());
        if !is_lunar(&root) {
            problems.extend(tree.layout_problems(&root, &listed, &vendors));
        }
        rust = tree.has_rust();
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let members = shown
        .iter()
        .filter(|v| !v.dir.is_empty())
        .map(|v| DerivedMember {
            id: v.id().to_string(),
            namespace: v.manifest.namespace.clone(),
            requires: v.manifest.requires.clone(),
        })
        .collect();
    Ok(DerivedRelease {
        tag: tag.to_string(),
        commit: fetched.commit.clone(),
        kind,
        name: root.name.clone(),
        description: root.description.clone(),
        license: root.license.spdx.clone(),
        lunar: root.lunar_version.clone(),
        namespace: (kind == Kind::Features).then(|| root.namespace.clone()),
        branches: root.branches.clone(),
        requires: root.requires.clone(),
        members,
        rust,
        plugins,
    })
}

/// The `requires` of the root vendor and of each of its members, as the
/// `vendor.toml` files of the fetched commit declare them; why they cannot
/// be read.
pub(crate) fn declared_requires(
    fetched: &Fetched,
) -> Result<Vec<crate::build::vendor_manifest::VendorDep>, Vec<String>> {
    let root = read_vendor(fetched, VENDOR_FILE)?
        .ok_or_else(|| vec![format!("the commit has no {VENDOR_FILE} at its root")])?;
    let mut requires = root.requires.clone();
    if root.has_features() {
        // lunar's repository is read as it always was; another one with
        // the paths that `vendor lock` reads, for the vendor.toml files
        // that its members do not list.
        let listed = if is_lunar(&root) {
            Vec::new()
        } else {
            fetched.paths().map_err(|e| vec![e])?
        };
        let indexed = indexed_paths(&skipped(&root), &listed);
        let vendors = feature_vendors(fetched, &root, &indexed)?;
        requires.extend(
            vendors
                .into_iter()
                .filter(|v| !v.dir.is_empty())
                .flat_map(|v| v.manifest.requires),
        );
    }
    Ok(requires)
}

/// Whether `root` is the root vendor.toml of lunar's repository, which
/// owns the root namespace.
fn is_lunar(root: &VendorManifest) -> bool {
    root.id == LUNAR_VENDOR && root.namespace.is_empty()
}

/// The top-level directories that a project skips in a repository with
/// root vendor.toml `root`: the reserved ones and those of its `skip`, as
/// [`is_skipped`] judges a name; once, not per path.
///
/// [`is_skipped`]: crate::build::vendor_manifest::is_skipped
fn skipped(root: &VendorManifest) -> HashSet<&str> {
    RESERVED_TOP
        .iter()
        .copied()
        .chain(root.skip.iter().map(String::as_str))
        .collect()
}

/// The top-level directory of `path`, or `path` itself at the root.
fn top(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

/// The entries of `listed` that a project indexes: those outside the
/// top-level directories `skipped`.
fn indexed_paths<'a>(skipped: &HashSet<&str>, listed: &'a [Listed]) -> Vec<&'a Listed> {
    listed
        .iter()
        .filter(|l| !skipped.contains(top(&l.path)))
        .collect()
}

/// The vendors of the repository with features of `fetched`, whose root
/// vendor.toml is `root` and whose indexed entries are `indexed`, or the
/// problems of its vendor.toml files. lunar's repository is read without
/// its paths, as the index always read it.
fn feature_vendors(
    fetched: &Fetched,
    root: &VendorManifest,
    indexed: &[&Listed],
) -> Result<Vec<IndexedVendor>, Vec<String>> {
    let mut texts = BTreeMap::new();
    for dir in &root.members {
        let file = member_file(dir);
        if let Some(bytes) = fetched.read(&file).map_err(|e| vec![e])? {
            texts.insert(file, bytes);
        }
    }
    let unlisted = if is_lunar(root) {
        Vec::new()
    } else {
        unlisted_member_file(root, indexed)
    };
    let VendorSet {
        vendors, problems, ..
    } = repository_vendors(root, &texts, &unlisted);
    if !problems.is_empty() {
        return Err(problems
            .into_iter()
            .map(|p| format!("{}: {}", p.file, p.message))
            .collect());
    }
    Ok(vendors)
}

/// The first vendor.toml of `indexed` below the root that `members` of
/// the root vendor.toml `root` does not list: the one path that
/// [`vendors_of`] needs to report it, whose work grows with the paths it
/// is given times the members.
fn unlisted_member_file(root: &VendorManifest, indexed: &[&Listed]) -> Vec<String> {
    let members: HashSet<&str> = root.members.iter().map(String::as_str).collect();
    let suffix = format!("/{VENDOR_FILE}");
    indexed
        .iter()
        .find(|l| {
            l.path
                .strip_suffix(&suffix)
                .is_some_and(|dir| !members.contains(dir))
        })
        .map(|l| vec![l.path.clone()])
        .unwrap_or_default()
}

/// The problem of the listed paths that are not plain: a backslash, or a
/// name that is empty, `.` or `..`. git refuses the empty, `.` and `..`
/// names; lunar refuses a backslash itself, which git allows on Unix.
/// lunar lays out no such path, and the index takes none.
fn odd_paths(listed: &[Listed]) -> Option<String> {
    summary(
        listed.iter().filter(|l| !plain_path(&l.path)),
        |first, more| {
            format!(
                "path {:?}{more} of the release has a backslash or a name that is empty, . or ..; git refuses those names and lunar refuses a backslash, so the index takes none",
                first.path
            )
        },
    )
}

/// One problem for every item of `items` that a rule refuses, however
/// many there are: `f` writes it for the first item, with `more` saying
/// how many others there are (empty when there are none).
fn summary<T>(
    items: impl IntoIterator<Item = T>,
    f: impl FnOnce(T, &str) -> String,
) -> Option<String> {
    let mut items = items.into_iter();
    let first = items.next()?;
    let more = match items.count() {
        0 => String::new(),
        n => format!(" (and {n} more such paths)"),
    };
    Some(f(first, &more))
}

/// Whether `path` lies strictly below directory `dir`.
fn below(path: &str, dir: &str) -> bool {
    path != dir && within(path, dir)
}

/// A set of directories, each with a mark, to find the ones that hold a
/// path in time linear in the path's length, whatever the number of
/// directories: a tree of names, node 0 the repository root.
struct Dirs<'a> {
    children: Vec<HashMap<&'a str, usize>>,
    marks: Vec<Option<usize>>,
}

impl<'a> Dirs<'a> {
    /// The directories `dirs`, each marked with its position.
    fn of(dirs: impl IntoIterator<Item = &'a str>) -> Self {
        let mut out = Self {
            children: vec![HashMap::new()],
            marks: vec![None],
        };
        for (mark, dir) in dirs.into_iter().enumerate() {
            let mut node = 0;
            if !dir.is_empty() {
                for name in dir.split('/') {
                    let next = out.marks.len();
                    node = *out.children[node].entry(name).or_insert(next);
                    if node == next {
                        out.children.push(HashMap::new());
                        out.marks.push(None);
                    }
                }
            }
            out.marks[node] = Some(mark);
        }
        out
    }

    /// The first value that `f` gives for a directory of the set that
    /// holds `path` strictly, outermost first; `f` takes the directory's
    /// mark and the rest of `path` below it.
    fn find<T>(&self, path: &str, mut f: impl FnMut(usize, &str) -> Option<T>) -> Option<T> {
        let mut node = 0;
        let mut rest = path;
        loop {
            if let Some(mark) = self.marks[node]
                && let Some(found) = f(mark, rest)
            {
                return Some(found);
            }
            let (name, below) = rest.split_once('/')?;
            node = *self.children[node].get(name)?;
            rest = below;
        }
    }
}

/// The definition files of a repository with features.
const DEFINITION_FILES: [&str; 3] = [FEATURE_FILE, SUBSYSTEM_FILE, GROUP_FILE];

/// The other files that a project reads, when they are there, directly
/// inside a feature directory.
///
/// These and the definition files must be regular files: the index's own
/// rule for publication, not one of project composition. A project reads
/// a symbolic link from git objects as the text of its target's name but
/// follows it in a checked-out tree, so the release could be read in two
/// ways. A project cannot read a submodule as a file at all.
const FEATURE_FILES: [&str; 3] = [CONFIG_FILE, BUILD_FILE, README_FILE];

/// The entries of a repository with features that hold its definitions,
/// as a project indexes them: outside the skipped top-level directories
/// and the plugins' data directories.
struct FeatureTree<'a> {
    kept: Vec<&'a Listed>,
    /// Each directory that holds a manifest.toml, subsystem.toml or
    /// group.toml, with the first of them.
    definitions: BTreeMap<&'a str, &'a str>,
    /// The feature directories: those with a manifest.toml, below the
    /// root and not inside another one; in order.
    features: Vec<&'a str>,
    /// The same, to find the feature that holds a path.
    feature_dirs: Dirs<'a>,
    /// What a project refuses in the tree whatever repository it is:
    /// features in data directories, definitions that are not files.
    problems: Vec<String>,
}

impl<'a> FeatureTree<'a> {
    /// The tree of the indexed entries `indexed` of the repository with
    /// root vendor.toml `root`, every vendor `vendors` (private members
    /// too) and the public plugins `plugins` whose plugin.toml a project's
    /// feature index sees.
    fn new(
        root: &VendorManifest,
        indexed: &[&'a Listed],
        vendors: &[IndexedVendor],
        plugins: &[&DerivedPlugin],
    ) -> Self {
        let mut problems = Vec::new();
        let data = DataDirs::new(root, vendors, plugins);
        let mut colliding = Vec::new();
        let mut kept = Vec::new();
        for &listed in indexed {
            let path = listed.path.as_str();
            let Some((dir, plugin, owner)) = data.holding(path) else {
                kept.push(listed);
                continue;
            };
            // A project leaves the files of a data directory out of its
            // features, and refuses a data directory with a feature in it.
            // Every such manifest counts, however many share a data
            // directory.
            if let Some(feature) = path.strip_suffix(&format!("/{FEATURE_FILE}")) {
                colliding.push((dir, path, plugin, owner, feature));
            }
        }
        problems.extend(summary(
            colliding,
            |(dir, path, plugin, owner, feature), more| {
                format!(
                    "{path}{more}: {dir}/ is a data directory of plugin {plugin} (vendor {owner}) and holds the feature {feature}; a data directory holds no features: rename the data directory or move the feature"
                )
            },
        ));
        let mut definitions = BTreeMap::new();
        let mut manifests = BTreeSet::new();
        let mut not_files = Vec::new();
        for &listed in &kept {
            let path = listed.path.as_str();
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            if !DEFINITION_FILES.contains(&name) {
                continue;
            }
            if !listed.is_regular() {
                not_files.push(listed);
            }
            if name == FEATURE_FILE {
                manifests.insert(dir);
            }
            definitions.entry(dir).or_insert(path);
        }
        problems.extend(summary(not_files, |first, more| {
            format!(
                "{}{more}: the definition file is a symbolic link or a submodule (mode {:06o}), not a regular file; the index publishes definitions as regular files only",
                first.path, first.mode
            )
        }));
        // A manifest directory inside another one is no feature: found
        // through its ancestors, not by pairs of directories.
        let manifest_dirs = Dirs::of(manifests.iter().copied().filter(|d| !d.is_empty()));
        let features: Vec<&str> = manifests
            .iter()
            .copied()
            .filter(|dir| !dir.is_empty() && manifest_dirs.find(dir, |_, _| Some(())).is_none())
            .collect();
        // A project reads these at each feature root only; elsewhere
        // such names are any other file.
        let feature_files = kept.iter().filter(|listed| {
            let (dir, name) = listed.path.rsplit_once('/').unwrap_or(("", &listed.path));
            FEATURE_FILES.contains(&name)
                && !listed.is_regular()
                && features.binary_search(&dir).is_ok()
        });
        problems.extend(summary(feature_files, |first, more| {
            format!(
                "{}{more}: the feature file is a symbolic link or a submodule (mode {:06o}), not a regular file; the index publishes {CONFIG_FILE}, {BUILD_FILE} and {README_FILE} of a feature as regular files only",
                first.path, first.mode
            )
        }));
        let feature_dirs = Dirs::of(features.iter().copied());
        Self {
            kept,
            definitions,
            features,
            feature_dirs,
            problems,
        }
    }

    /// Whether a feature holds a Rust source outside its `patches/`, as
    /// [`has_rust`] judges a feature's files: one pass over the paths. A
    /// project lists paths whatever their mode, so a symbolic link or a
    /// submodule named `*.rs` counts, as it does there.
    fn has_rust(&self) -> bool {
        self.kept.iter().any(|listed| {
            listed.path.ends_with(".rs")
                && self
                    .feature_dirs
                    .find(&listed.path, |_, rest| Some(has_rust(&[rest.to_string()])))
                    .unwrap_or(false)
        })
    }

    /// The layout problems of a repository with features other than
    /// lunar's, with root vendor.toml `root`, every entry `listed` and
    /// every vendor `vendors`, as a project that composes it finds them:
    /// definitions outside the root namespace, include paths outside its
    /// include directory, members in a feature.
    fn layout_problems(
        &self,
        root: &VendorManifest,
        listed: &[Listed],
        vendors: &[IndexedVendor],
    ) -> Vec<String> {
        let (id, namespace) = (&root.id, &root.namespace);
        let mut out = Vec::new();
        let outside = self
            .definitions
            .iter()
            .filter(|(dir, _)| !below(dir, namespace));
        out.extend(summary(outside, |(dir, file), more| {
            let shown = if dir.is_empty() {
                "\"\" (the repository root)"
            } else {
                dir
            };
            format!(
                "{file}{more}: definition directory {shown} of repository {id} is not below its root namespace {namespace}/; every feature, subsystem and group of a repository other than lunar's lies below its namespace"
            )
        }));
        // include/ is read whatever skip says, as a project reads it; a
        // path that is not plain is refused for the whole listing.
        let include = format!("{INCLUDE_DIR}/{namespace}");
        let stray = listed
            .iter()
            .filter(|l| below(&l.path, INCLUDE_DIR) && !within(&l.path, &include));
        out.extend(summary(stray, |first, more| {
            format!(
                "include path {}{more} of repository {id} lies outside {include}/; a repository other than lunar's keeps its headers below its own include directory",
                first.path
            )
        }));
        let in_features = vendors
            .iter()
            .filter(|v| !v.dir.is_empty())
            .filter_map(|v| {
                let dir = v.dir.as_str();
                self.features
                    .binary_search(&dir)
                    .ok()
                    .map(|_| dir)
                    .or_else(|| self.feature_dirs.find(dir, |f, _| Some(self.features[f])))
                    .map(|feature| (dir, feature))
            });
        out.extend(summary(in_features, |(dir, feature), more| {
            format!(
                "{VENDOR_FILE}: members entry {dir}{more} is the feature {feature} or lies inside it; a member directory holds features"
            )
        }));
        out
    }
}

/// The data directories of the plugins of a repository, as a project
/// gives them: each valid data name of a plugin in the root of each
/// vendor of the plugin's scope ([`scope_vendors`]: the plugin's vendor
/// and every vendor that requires it). Only the public plugins that the
/// release shows are known: a private member's plugin gives none here.
/// A plugin in a skipped top-level directory gives none either: a
/// project's feature index does not see its plugin.toml.
///
/// [`scope_vendors`]: crate::build::index::scope_vendors
struct DataDirs<'a> {
    vendors: &'a [IndexedVendor],
    /// Each vendor directory, marked with the vendor's position.
    vendor_dirs: Dirs<'a>,
    /// By vendor: the vendor's ID and the IDs it requires (features or
    /// not optional alike), whose plugins' data it holds.
    scopes: Vec<HashSet<&'a str>>,
    /// By data name: the plugins that have it.
    by_name: HashMap<&'a str, Vec<usize>>,
    plugins: &'a [&'a DerivedPlugin],
    /// By plugin: the ID of its vendor.
    owners: Vec<&'a str>,
}

impl<'a> DataDirs<'a> {
    fn new(
        root: &'a VendorManifest,
        vendors: &'a [IndexedVendor],
        plugins: &'a [&'a DerivedPlugin],
    ) -> Self {
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, plugin) in plugins.iter().enumerate() {
            for name in plugin.data.iter().filter(|n| valid_data_name(n)) {
                by_name.entry(name.as_str()).or_default().push(index);
            }
        }
        Self {
            vendors,
            vendor_dirs: Dirs::of(vendors.iter().map(|v| v.dir.as_str())),
            scopes: vendors
                .iter()
                .map(|v| {
                    std::iter::once(v.id())
                        .chain(v.manifest.required())
                        .collect()
                })
                .collect(),
            by_name,
            plugins,
            owners: plugins
                .iter()
                .map(|p| p.vendor.as_deref().unwrap_or(&root.id))
                .collect(),
        }
    }

    /// The data directory that holds `path` strictly, with its plugin and
    /// the plugin's vendor.
    fn holding(&self, path: &str) -> Option<(String, &'a str, &'a str)> {
        self.vendor_dirs.find(path, |vendor, rest| {
            let (name, below) = rest.split_once('/')?;
            if below.is_empty() {
                return None;
            }
            let plugin = self
                .by_name
                .get(name)?
                .iter()
                .copied()
                .find(|&p| self.scopes[vendor].contains(self.owners[p]))?;
            Some((
                vendor_path(&self.vendors[vendor], name),
                self.plugins[plugin].name.as_str(),
                self.owners[plugin],
            ))
        })
    }
}

/// The vendors of the repository with features whose root vendor.toml is
/// `root`, and the problems of their files and `requires`. lunar's
/// repository resolves its `requires` on its own; another repository
/// requires vendors of other repositories (`lunar` at least), which a
/// project resolves when it composes the repositories: only the
/// `requires` among its own vendors are resolved here.
fn repository_vendors(
    root: &VendorManifest,
    texts: &BTreeMap<String, Vec<u8>>,
    paths: &[String],
) -> VendorSet {
    if root.id == LUNAR_VENDOR {
        return vendor_set(Some(root), texts, paths);
    }
    let mut set = vendors_of(Some(root), texts, paths);
    if set.problems.is_empty() {
        set.problems
            .extend(resolve_with(&set.vendors, true).problems);
    }
    set
}

/// The `vendor.toml` at `file` of the commit, parsed and checked.
fn read_vendor(fetched: &Fetched, file: &str) -> Result<Option<VendorManifest>, Vec<String>> {
    let Some(bytes) = fetched.read(file).map_err(|e| vec![e])? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|_| vec![format!("{file}: not UTF-8")])?;
    VendorManifest::parse(&text).map(Some).map_err(|messages| {
        messages
            .into_iter()
            .map(|m| format!("{file}: {m}"))
            .collect()
    })
}

/// What the index records of a plugin of the vendor `owner` (a member;
/// `None` for the root vendor).
fn plugin_row(manifest: &Manifest, owner: Option<String>) -> DerivedPlugin {
    let entry = &manifest.entry;
    let entry = if entry.bin.is_some() {
        Some(EntryKind::Bin)
    } else if entry.exec.is_some() {
        Some(EntryKind::Exec)
    } else if entry.cargo.is_some() {
        Some(EntryKind::Cargo)
    } else {
        None
    };
    DerivedPlugin {
        name: manifest.name.clone(),
        vendor: owner,
        version: manifest.version.clone(),
        summary: manifest.description.clone(),
        permission: manifest.effective_permission(),
        entry,
        hooks: manifest.hooks.clone(),
        table: manifest.table.clone(),
        keys: manifest.keys.keys().cloned().collect(),
        commands: manifest.commands.clone(),
        reads: manifest.reads.clone(),
        data: manifest.data.clone(),
        requires: manifest.requires.clone(),
    }
}
