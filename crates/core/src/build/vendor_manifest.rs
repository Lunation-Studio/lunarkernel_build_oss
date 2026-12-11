// SPDX-License-Identifier: Apache-2.0
//! `vendor.toml`: the metadata file at the root of a vendor repository.
//!
//! A vendor says what it is (ID, name, namespace, visibility, the kernel
//! branches it serves, its default license) and which top-level directories
//! hold no features. `lunar.toml` only says where to fetch the vendor from.
//! The public contract is `docs/en/spec/vendor.md`; [`json_schema`] is the
//! machine-readable form of the same rules (`lunar schema vendor`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::build::feature::ANY_BRANCH;
use crate::build::index::INCLUDE_DIR;
use crate::build::problem::{Problem, codes};
use crate::config::{LUNAR_VENDOR, MAX_FEATURE_ID_DEPTH, is_feature_id, is_identifier};

/// The version of this lunar, compared with `lunar_version`.
pub(crate) const LUNAR_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The file at the vendor repository root.
pub const VENDOR_FILE: &str = "vendor.toml";
/// The `schema` this lunar reads and writes.
pub const VENDOR_SCHEMA: u32 = 1;
/// Top-level directories a build never scans for features, whatever `skip`
/// says: the git directory and the directories the build gives a meaning by
/// name (shared headers, exemptions). A plugin's data directories are not
/// scanned either, but their names come from the plugins
/// ([`crate::build::index::DataDir`]).
pub const RESERVED_TOP: &[&str] = &[".git", INCLUDE_DIR, "allow"];

/// Directory names that a member's namespace may not pass through: `hw/`
/// and `tests/` below a vendor's namespace hold its hardware drivers and
/// test fixtures, which a member registered inside them would take over.
const MEMBER_RESERVED: &[&str] = &["hw", "tests"];
/// The keys that only a vendor with features (one that sets `namespace`)
/// may write.
const FEATURE_KEYS: &[&str] = &["branches", "members", "skip", "vendors"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorManifest {
    pub schema: u32,
    /// The oldest lunar that reads this file, `X.Y` or `X.Y.Z`; files that
    /// use fields added after schema 1 was first published set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lunar_version: Option<String>,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The prefix of the vendor's feature IDs; empty for the vendor that owns
    /// the root namespace. A file without the key is a vendor without
    /// features ([`has_features`](Self::has_features)), which holds only
    /// plugins.
    #[serde(default)]
    pub namespace: String,
    pub visibility: Visibility,
    /// `["*"]` or the kernel branches the vendor serves; empty for a vendor
    /// without features.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    /// Top-level directories that hold no features, in addition to
    /// [`RESERVED_TOP`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
    /// Directories of member vendors in the same repository (root vendor
    /// only). Each holds its own `vendor.toml`, and its `namespace` is the
    /// directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// Dependencies of this vendor. A feature's relations may only name
    /// features of its own vendor or of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<VendorDep>,
    /// Plugin directories of this vendor, relative to the repository root:
    /// inside the member's directory for a member, outside every member's
    /// directory for the root vendor. `lunar vendor lock` locks each with
    /// the repository's commit, except one that the project's plugin
    /// overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    /// Where the vendors of `requires` that live in other repositories are
    /// fetched from. The format is read, but lunar cannot fetch them yet:
    /// the key is an error whenever it is present, even as `[]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendors: Option<Vec<VendorSource>>,
    pub license: License,
    /// Whether the file sets `namespace`: a vendor with features. Set by
    /// [`parse`](Self::parse) from the keys of the file.
    #[serde(skip)]
    features: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VendorDep {
    Hard(String),
    Optional(OptDep),
    /// `{ id, features = false[, optional = true] }`: a vendor without
    /// features, whose plugins the vendor may use.
    Plugins(PluginDep),
}

/// A `requires` entry with `features = false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginDep {
    pub id: String,
    features: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// A `requires` entry with `features = false` of a vendor of a repository
/// with features. The repository's own checks only record it: whether the
/// project loads that vendor is a check of the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginVendorDep {
    /// The vendor without features.
    pub id: String,
    pub optional: bool,
    /// The vendor of the repository whose `requires` lists it.
    pub declared_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptDep {
    pub id: String,
    pub namespace: String,
    optional: bool,
}

impl VendorDep {
    fn id(&self) -> &str {
        match self {
            Self::Hard(id) => id,
            Self::Optional(dep) => &dep.id,
            Self::Plugins(dep) => &dep.id,
        }
    }
}

impl std::fmt::Display for VendorDep {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hard(id) => fmt.write_str(id),
            Self::Optional(dep) => write!(fmt, "{} (optional, {})", dep.id, dep.namespace),
            Self::Plugins(dep) if dep.optional => {
                write!(fmt, "{} (optional, without features)", dep.id)
            }
            Self::Plugins(dep) => write!(fmt, "{} (without features)", dep.id),
        }
    }
}

/// A vendor that loaded vendors list as optional in `requires` but that the
/// project does not load. Its namespace still decides which IDs belong to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsentVendor {
    pub id: String,
    pub namespace: String,
    /// The loaded vendors that list it, in load order.
    pub declared_by: Vec<String>,
}

impl AbsentVendor {
    /// Why a feature of this vendor is not available, for messages.
    pub fn reason(&self) -> String {
        format!("vendor {} is not loaded ({})", self.id, self.optional_for())
    }

    /// `optional for vendor a` or `optional for vendors a, b`.
    pub fn optional_for(&self) -> String {
        format!(
            "optional for vendor{} {}",
            if self.declared_by.len() == 1 { "" } else { "s" },
            self.declared_by.join(", ")
        )
    }
}

/// One entry of `vendors`: a vendor of another repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorSource {
    pub id: String,
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

/// Where the effective visibility of a feature comes from: the
/// `visibility` of its own `manifest.toml`, or that of its vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VisibilitySource {
    Feature,
    Vendor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct License {
    pub spdx: String,
}

impl VendorManifest {
    /// Parses and validates `vendor.toml`. Every problem is returned, one
    /// message each, without the file name.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let table: toml::Table = toml::from_str(text).map_err(|err| vec![one_line(&err)])?;
        match table.get("schema") {
            Some(toml::Value::Integer(n)) if *n == i64::from(VENDOR_SCHEMA) => {}
            Some(toml::Value::Integer(n)) => {
                return Err(vec![format!(
                    "unsupported schema {n}; this lunar reads schema {VENDOR_SCHEMA} (a newer lunar may read it)"
                )]);
            }
            Some(_) => return Err(vec!["schema must be an integer".to_string()]),
            None => {
                return Err(vec![format!(
                    "missing schema (write schema = {VENDOR_SCHEMA})"
                )]);
            }
        }
        if let Some(toml::Value::String(wanted)) = table.get("lunar_version")
            && let Some(wanted_parts) = version_parts(wanted)
            && wanted_parts > version_parts(LUNAR_VERSION).unwrap_or_default()
        {
            return Err(vec![format!(
                "needs lunar {wanted} or newer (this is lunar {LUNAR_VERSION})"
            )]);
        }
        let deps = dep_problems(&table);
        if !deps.is_empty() {
            return Err(deps);
        }
        let mut manifest: Self = toml::from_str(text).map_err(|err| vec![one_line(&err)])?;
        manifest.features = table.contains_key("namespace");
        let mut problems = Vec::new();
        if manifest.features {
            if !table.contains_key("branches") {
                return Err(vec!["missing field `branches`".to_string()]);
            }
        } else {
            for key in FEATURE_KEYS {
                if table.contains_key(*key) {
                    problems.push(format!(
                        "{key} is only for a vendor with features: without namespace, the vendor holds only plugins"
                    ));
                }
            }
        }
        problems.extend(manifest.problems());
        if problems.is_empty() {
            Ok(manifest)
        } else {
            Err(problems)
        }
    }

    /// Whether the vendor has features (its file sets `namespace`). A
    /// vendor without features holds only plugins: no index scans it.
    pub fn has_features(&self) -> bool {
        self.features
    }

    /// The vendors with features that `requires` lists.
    pub fn required(&self) -> impl Iterator<Item = &str> {
        self.requires
            .iter()
            .filter(|dep| !matches!(dep, VendorDep::Plugins(_)))
            .map(VendorDep::id)
    }

    /// The vendors with features that `requires` lists without `optional`.
    pub fn hard_required(&self) -> impl Iterator<Item = &str> {
        self.requires.iter().filter_map(|dep| match dep {
            VendorDep::Hard(id) => Some(id.as_str()),
            VendorDep::Optional(_) | VendorDep::Plugins(_) => None,
        })
    }

    pub fn optional(&self) -> impl Iterator<Item = &OptDep> {
        self.requires.iter().filter_map(|dep| match dep {
            VendorDep::Optional(dep) => Some(dep),
            VendorDep::Hard(_) | VendorDep::Plugins(_) => None,
        })
    }

    /// The `requires` entries with `features = false`.
    pub fn plugin_vendors(&self) -> impl Iterator<Item = &PluginDep> {
        self.requires.iter().filter_map(|dep| match dep {
            VendorDep::Plugins(dep) => Some(dep),
            VendorDep::Hard(_) | VendorDep::Optional(_) => None,
        })
    }

    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(version) = &self.lunar_version
            && version_parts(version).is_none()
        {
            out.push(format!(
                "lunar_version {version:?} must look like \"0.2\" or \"0.2.1\""
            ));
        }
        if !is_vendor_id(&self.id) {
            out.push(format!(
                "id {:?} must be lower-case letters, digits and '-', starting with a letter or digit",
                self.id
            ));
        }
        if self.name.trim().is_empty() {
            out.push("name must not be empty".to_string());
        } else if self.name.chars().any(|c| c.is_control() || c == '$') {
            // The name becomes the title of the generated Kconfig menu.
            out.push(format!(
                "name {:?} must be one line without control characters or '$'",
                self.name
            ));
        }
        if !self.namespace.is_empty() && !is_member_dir(&self.namespace) {
            out.push(format!(
                "namespace {:?} must be \"\" or a directory path of 1 to {} names of lower-case letters, digits and '_'",
                self.namespace,
                MAX_FEATURE_ID_DEPTH - 1
            ));
        }
        for (i, dir) in self.members.iter().enumerate() {
            if !is_member_dir(dir) {
                out.push(format!(
                    "members entry {dir:?} must be a directory path of 1 to {} names of lower-case letters, digits and '_'",
                    MAX_FEATURE_ID_DEPTH - 1
                ));
            } else if self.members[..i].contains(dir) {
                out.push(format!("members lists {dir} more than once"));
            } else if is_skipped(Some(self), top(dir)) {
                out.push(format!(
                    "members entry {dir} is in a directory the index skips"
                ));
            } else if let Some(name) = dir.split('/').find(|name| MEMBER_RESERVED.contains(name)) {
                out.push(format!(
                    "members entry {dir} is in a {name}/ directory, which holds the drivers or test fixtures of the vendor around it"
                ));
            }
        }
        for (i, path) in self.plugins.iter().enumerate() {
            if !crate::plugin::vendor::valid_path(path) {
                out.push(format!(
                    "plugins entry {path:?} must be a directory of the repository: a relative path of names of letters, digits, '.', '_' and '-', without '.', '..' or .git"
                ));
            } else if self.plugins[..i].contains(path) {
                out.push(format!("plugins lists {path} more than once"));
            }
        }
        if let Some(vendors) = self.vendors.as_ref().filter(|_| self.features) {
            let ids: Vec<&str> = vendors.iter().map(|v| v.id.as_str()).collect();
            let listed = if ids.is_empty() {
                String::new()
            } else {
                format!(" ({})", ids.join(", "))
            };
            out.push(format!(
                "vendors{listed} is not supported yet: lunar fetches only the vendors that lunar.toml lists; list them there and remove the key"
            ));
        }
        if self.features && self.branches.is_empty() {
            out.push("branches must not be empty (use [\"*\"] for all branches)".to_string());
        }
        if self.branches.iter().any(|b| b == ANY_BRANCH) && self.branches.len() > 1 {
            out.push("branches: \"*\" must be the only entry".to_string());
        }
        for (i, branch) in self.branches.iter().enumerate() {
            if branch != ANY_BRANCH && !is_identifier(branch) {
                out.push(format!("branches entry {branch:?} is not a branch name"));
            } else if self.branches[..i].contains(branch) {
                out.push(format!("branches lists {branch} more than once"));
            }
        }
        for (i, dir) in self.skip.iter().enumerate() {
            if RESERVED_TOP.contains(&dir.as_str()) {
                out.push(format!(
                    "skip lists {dir:?}, which builds always skip; remove it"
                ));
            } else if !is_top_dir_name(dir) {
                out.push(format!(
                    "skip entry {dir:?} must be one top-level directory name (letters, digits, '.', '_', '-'; not starting with '.')"
                ));
            } else if self.skip[..i].contains(dir) {
                out.push(format!("skip lists {dir} more than once"));
            }
        }
        if self.license.spdx.trim().is_empty() {
            out.push("license.spdx must not be empty".to_string());
        }
        out
    }

    /// Whether the index skips top-level directory `name`.
    pub fn skips(&self, name: &str) -> bool {
        is_skipped(Some(self), name)
    }
}

/// Whether the index skips top-level directory `name` of a repository with
/// `manifest` (`None` without `vendor.toml`: only [`RESERVED_TOP`]).
pub fn is_skipped(manifest: Option<&VendorManifest>, name: &str) -> bool {
    RESERVED_TOP.contains(&name) || manifest.is_some_and(|m| m.skip.iter().any(|s| s == name))
}

/// A vendor of an indexed repository: the root vendor or one of its
/// members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexedVendor {
    /// The vendor's directory relative to the repository root; `""` for the
    /// root vendor.
    pub dir: String,
    /// The ID of the vendor whose `members` lists this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_of: Option<String>,
    pub manifest: VendorManifest,
}

impl IndexedVendor {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// The path of this vendor's `vendor.toml` from the repository root.
    pub fn file(&self) -> String {
        member_file(&self.dir)
    }

    /// Whether this vendor serves kernel branch `branch`.
    pub fn serves(&self, branch: &str) -> bool {
        self.manifest
            .branches
            .iter()
            .any(|b| b == ANY_BRANCH || b == branch)
    }
}

/// The `vendor.toml` of member directory `dir` (`""`: the root).
pub fn member_file(dir: &str) -> String {
    if dir.is_empty() {
        VENDOR_FILE.to_string()
    } else {
        format!("{dir}/{VENDOR_FILE}")
    }
}

fn dep_problems(table: &toml::Table) -> Vec<String> {
    let Some(items) = table.get("requires") else {
        return Vec::new();
    };
    let Some(items) = items.as_array() else {
        return vec!["requires must be an array".to_string()];
    };
    let own = table.get("id").and_then(toml::Value::as_str);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (pos, item) in items.iter().enumerate() {
        let mut push = |msg: &str| out.push(format!("requires entry {} {msg}", pos + 1));
        let id = match item {
            toml::Value::String(id) => id.as_str(),
            toml::Value::Table(dep) if dep.contains_key("features") => {
                for key in dep.keys() {
                    if !matches!(key.as_str(), "id" | "features" | "optional" | "namespace") {
                        push(&format!("has unknown key {key:?}"));
                    }
                }
                match dep.get("features") {
                    Some(toml::Value::Boolean(false)) => {}
                    Some(toml::Value::Boolean(true)) => push(
                        "has features = true: drop features; vendors with features are the default",
                    ),
                    _ => push("must set features = false"),
                }
                if dep.contains_key("namespace") {
                    push(
                        "has features = false and namespace; a vendor without features has no namespace",
                    );
                }
                match dep.get("optional") {
                    None | Some(toml::Value::Boolean(true)) => {}
                    Some(_) => {
                        push("has optional other than true; a hard dependency leaves optional out")
                    }
                }
                let Some(id) = dep.get("id").and_then(toml::Value::as_str) else {
                    push("must set id to a vendor ID");
                    continue;
                };
                id
            }
            toml::Value::Table(dep) => {
                for key in dep.keys() {
                    if !matches!(key.as_str(), "id" | "namespace" | "optional") {
                        push(&format!("has unknown key {key:?}"));
                    }
                }
                match dep.get("optional").and_then(toml::Value::as_bool) {
                    Some(true) => {}
                    Some(false) => {
                        push("has optional = false; hard dependencies are written as strings")
                    }
                    None => push("must set optional = true"),
                }
                match dep.get("namespace").and_then(toml::Value::as_str) {
                    Some(ns) if ns.is_empty() || is_member_dir(ns) => {}
                    _ => push(&format!(
                        "must set namespace to \"\" or a directory path of 1 to {} names of lower-case letters, digits and '_'",
                        MAX_FEATURE_ID_DEPTH - 1
                    )),
                }
                let Some(id) = dep.get("id").and_then(toml::Value::as_str) else {
                    push("must set id to a vendor ID");
                    continue;
                };
                id
            }
            _ => {
                push("must be a vendor ID string or an optional dependency table");
                continue;
            }
        };
        if !is_vendor_id(id) {
            push(&format!("has {id:?}, which is not a vendor ID"));
        } else if own == Some(id) {
            push("names the vendor itself");
        } else if !seen.insert(id) {
            push(&format!("lists {id} more than once"));
        }
    }
    out
}

/// The vendors of a repository: the root vendor and the members it lists,
/// read from `texts` (the bytes of each member's `vendor.toml` by path, a
/// missing member file absent). `paths` are the indexed paths of the
/// repository, used to find `vendor.toml` files that no `members` entry
/// names. Every problem found is returned; any problem means the features
/// cannot be attributed to vendors and the index must stop. `requires` is
/// not resolved ([`resolve`]): `absent` and `plugin_vendor_deps` stay
/// empty.
pub fn vendors_of(
    root: Option<&VendorManifest>,
    texts: &BTreeMap<String, Vec<u8>>,
    paths: &[String],
) -> VendorSet {
    let mut problems = Vec::new();
    let mut vendors = Vec::new();
    let error = |code, file: &str, message: String| Problem::new(code, None, file, message);
    if root.is_some_and(|root| !root.has_features()) {
        problems.push(error(
            codes::E_VENDOR,
            VENDOR_FILE,
            NOT_A_VENDOR_SOURCE.to_string(),
        ));
        return VendorSet {
            problems,
            ..VendorSet::default()
        };
    }
    if let Some(root) = root {
        let root_ns_problem = root_namespace_problem(root);
        if let Some(message) = &root_ns_problem {
            problems.push(error(codes::E_VENDOR_NS, VENDOR_FILE, message.clone()));
        }
        vendors.push(IndexedVendor {
            dir: String::new(),
            member_of: None,
            manifest: root.clone(),
        });
        for dir in &root.members {
            let file = member_file(dir);
            if let Some(outer) = root.members.iter().find(|o| below(dir, o)) {
                problems.push(error(
                    codes::E_VENDOR_NS,
                    VENDOR_FILE,
                    format!("members entry {dir} lies inside the member {outer}; members cannot be nested"),
                ));
            }
            if root.id != LUNAR_VENDOR && root_ns_problem.is_none() && !below(dir, &root.namespace)
            {
                problems.push(error(
                    codes::E_VENDOR_NS,
                    VENDOR_FILE,
                    format!(
                        "members entry {dir} lies outside {}/, the namespace of the root vendor {}; the members of a repository with features other than lunar's lie below its namespace",
                        root.namespace, root.id
                    ),
                ));
            }
            let Some(bytes) = texts.get(&file) else {
                problems.push(error(
                    codes::E_VENDOR,
                    VENDOR_FILE,
                    format!("members entry {dir} has no {file}"),
                ));
                continue;
            };
            let member = match VendorManifest::parse(&String::from_utf8_lossy(bytes)) {
                Ok(member) => member,
                Err(messages) => {
                    problems.extend(
                        messages
                            .into_iter()
                            .map(|m| error(codes::E_VENDOR, &file, m)),
                    );
                    continue;
                }
            };
            problems.extend(member_problems(root, dir, &member, &vendors));
            vendors.push(IndexedVendor {
                dir: dir.clone(),
                member_of: Some(root.id.clone()),
                manifest: member,
            });
        }
    }
    for path in paths {
        if let Some(dir) = path.strip_suffix(&format!("/{VENDOR_FILE}"))
            && !root.is_some_and(|r| r.members.iter().any(|m| m == dir))
        {
            problems.push(error(
                codes::E_VENDOR_NS,
                path,
                format!("vendor.toml in {dir}, which members of the root vendor.toml does not list; add {dir:?} to members or remove the file"),
            ));
        }
    }
    problems.extend(plugin_place_problems(&vendors));
    VendorSet {
        vendors,
        problems,
        ..VendorSet::default()
    }
}

/// The problem with the namespace of root vendor `root`, which has
/// features: the [`LUNAR_VENDOR`] vendor owns the root namespace `""`; the
/// root vendor of any other repository with features owns one top-level
/// name, and its features and members lie below it.
fn root_namespace_problem(root: &VendorManifest) -> Option<String> {
    let ns = root.namespace.as_str();
    if root.id == LUNAR_VENDOR {
        return (!ns.is_empty()).then(|| {
            format!(
                "namespace {ns:?}: the {LUNAR_VENDOR} vendor owns the root namespace \"\"; vendors with a prefix are members of it (members = [...])"
            )
        });
    }
    if ns.is_empty() {
        Some(format!(
            "namespace \"\" belongs to the {LUNAR_VENDOR} vendor: a repository with features other than lunar's owns one top-level name; set namespace = \"<name>\" and put its features below <name>/"
        ))
    } else if !ns
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        Some(format!(
            "namespace {ns:?} must be one top-level name of lower-case letters, digits and '_': a repository with features other than lunar's owns one top-level directory"
        ))
    } else if RESERVED_TOP.contains(&ns) || MEMBER_RESERVED.contains(&ns) {
        Some(format!(
            "namespace {ns:?} is a directory name the build gives a meaning; choose another top-level name"
        ))
    } else if ns == LUNAR_VENDOR {
        Some(format!(
            "namespace {ns:?} is reserved: lunar/ is the kernel directory of every feature and include/lunar/ holds lunar's headers; choose another top-level name"
        ))
    } else {
        None
    }
}

/// The vendors of a repository and the problems [`vendors_of`] finds, then
/// those [`resolve`] finds in its vendors' `requires`, in that order.
pub fn vendor_set(
    root: Option<&VendorManifest>,
    texts: &BTreeMap<String, Vec<u8>>,
    paths: &[String],
) -> VendorSet {
    let mut set = vendors_of(root, texts, paths);
    let Resolution {
        absent,
        plugin_vendor_deps,
        problems,
    } = resolve(&set.vendors);
    set.absent = absent;
    set.plugin_vendor_deps = plugin_vendor_deps;
    set.problems.extend(problems);
    set
}

/// The message of a feature index whose root `vendor.toml` has no
/// `namespace`.
pub const NOT_A_VENDOR_SOURCE: &str =
    "a vendor without features is not a vendor source; list it in the vendor list of lunar.toml";

/// What [`vendor_set`] finds in a repository with features.
#[derive(Debug, Clone, Default)]
pub struct VendorSet {
    /// The root vendor and its members, root first.
    pub vendors: Vec<IndexedVendor>,
    /// The optional vendors with features that the set names but does not
    /// hold.
    pub absent: Vec<AbsentVendor>,
    /// The `requires` entries with `features = false`, in vendor order.
    pub plugin_vendor_deps: Vec<PluginVendorDep>,
    pub problems: Vec<Problem>,
}

/// The plugin directories of `vendors`, each with the vendor that declares
/// it, in vendor order (the root first) and then as written.
pub fn plugin_dirs(vendors: &[IndexedVendor]) -> Vec<(&IndexedVendor, &str)> {
    vendors
        .iter()
        .flat_map(|v| v.manifest.plugins.iter().map(move |p| (v, p.as_str())))
        .collect()
}

/// Plugin directories outside the directory of the vendor that declares
/// them: a member's lie inside its directory, the root vendor's outside
/// every member's, so that the directory says whose plugin it is.
fn plugin_place_problems(vendors: &[IndexedVendor]) -> Vec<Problem> {
    let mut out = Vec::new();
    for (vendor, path) in plugin_dirs(vendors) {
        let file = vendor.file();
        if !vendor.dir.is_empty() {
            if !below(path, &vendor.dir) {
                out.push(Problem::new(
                    codes::E_VENDOR,
                    None,
                    &file,
                    format!(
                        "plugins entry {path} lies outside the member's directory {}; a member lists plugins inside its directory, as paths from the repository root",
                        vendor.dir
                    ),
                ));
            }
        } else if let Some(member) = vendors
            .iter()
            .find(|m| !m.dir.is_empty() && (path == m.dir || below(path, &m.dir)))
        {
            out.push(Problem::new(
                codes::E_VENDOR,
                None,
                &file,
                format!(
                    "plugins entry {path} lies inside the member {} ({}); the member's vendor.toml lists it",
                    member.id(),
                    member.dir
                ),
            ));
        }
    }
    out
}

fn member_problems(
    root: &VendorManifest,
    dir: &str,
    member: &VendorManifest,
    seen: &[IndexedVendor],
) -> Vec<Problem> {
    let file = member_file(dir);
    let mut out = Vec::new();
    let mut push = |code, message: String| out.push(Problem::new(code, None, &file, message));
    if !member.has_features() {
        push(
            codes::E_VENDOR,
            format!(
                "a member vendor has features: set namespace = {dir:?}; a vendor without features is a repository of its own"
            ),
        );
    } else if member.namespace != dir {
        push(
            codes::E_VENDOR_NS,
            format!(
                "namespace {:?} must be the member's directory {dir:?}: feature IDs are paths from the repository root",
                member.namespace
            ),
        );
    }
    if seen.iter().any(|v| v.manifest.id == member.id) {
        push(
            codes::E_VENDOR,
            format!(
                "id {:?} is already the ID of another vendor of the repository",
                member.id
            ),
        );
    }
    if !member.members.is_empty() {
        push(
            codes::E_VENDOR,
            "a member vendor cannot list members".to_string(),
        );
    }
    if !member.skip.is_empty() {
        push(
            codes::E_VENDOR,
            "a member vendor cannot list skip; the root vendor.toml lists the top-level directories".to_string(),
        );
    }
    if !root.branches.iter().any(|b| b == ANY_BRANCH) {
        for branch in &member.branches {
            if !root.branches.contains(branch) {
                push(
                    codes::E_VENDOR,
                    format!(
                        "branches entry {branch:?} is not a branch of the parent vendor {} ({})",
                        root.id,
                        root.branches.join(", ")
                    ),
                );
            }
        }
    }
    if root.visibility == Visibility::Private && member.visibility == Visibility::Public {
        push(
            codes::E_VENDOR,
            format!(
                "visibility public inside the private vendor {}; a member cannot be more visible than its parent",
                root.id
            ),
        );
    }
    out
}

/// What [`resolve`] finds in the `requires` entries of a set of vendors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    /// The optional vendors with features that the set names but does not
    /// hold.
    pub absent: Vec<AbsentVendor>,
    /// The `requires` entries with `features = false`, in vendor order.
    pub plugin_vendor_deps: Vec<PluginVendorDep>,
    pub problems: Vec<Problem>,
}

/// Resolves the `requires` entries of `vendors`: entries that name no
/// vendor of the set, and cycles. It runs over the vendors of one
/// repository, or over those of every repository with features of a
/// project, so that a `requires` naming a vendor of another repository
/// resolves. Entries with `features = false` are only recorded: they name
/// vendors without features, which the project checks.
pub fn resolve(vendors: &[IndexedVendor]) -> Resolution {
    resolve_with(vendors, false)
}

/// [`resolve`], where a hard entry that names a vendor of no repository
/// read is not a problem when `unread` (some repository with features
/// could not be read, so the vendor may be one of its): what it depends
/// on is left unchecked.
pub fn resolve_with(vendors: &[IndexedVendor], unread: bool) -> Resolution {
    let mut out = Vec::new();
    let mut plugin_deps = Vec::new();
    let mut absent: BTreeMap<String, AbsentVendor> = BTreeMap::new();
    let position = |id: &str| vendors.iter().position(|v| v.manifest.id == id);
    let mut edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); vendors.len()];
    for (i, vendor) in vendors.iter().enumerate() {
        for dep in &vendor.manifest.requires {
            let id = dep.id();
            let mut push = |message| {
                out.push(Problem::new(
                    codes::E_VENDOR_DEP,
                    None,
                    vendor.file(),
                    message,
                ));
            };
            if let VendorDep::Plugins(plugins) = dep {
                if position(id).is_some() {
                    push(format!(
                        "vendor {id} is in this repository and has features; drop features = false"
                    ));
                } else {
                    plugin_deps.push(PluginVendorDep {
                        id: id.to_string(),
                        optional: plugins.optional,
                        declared_by: vendor.id().to_string(),
                    });
                }
                continue;
            }
            match position(id) {
                Some(pos) => {
                    if let VendorDep::Optional(opt) = dep
                        && opt.namespace != vendors[pos].manifest.namespace
                    {
                        push(format!(
                            "requires names optional vendor {id} with namespace {:?}, but it is loaded with namespace {:?}",
                            opt.namespace, vendors[pos].manifest.namespace
                        ));
                    }
                    if pos != i {
                        edges[i].insert(pos);
                    }
                }
                None => match dep {
                    VendorDep::Plugins(_) => {}
                    VendorDep::Hard(_) if unread => {}
                    VendorDep::Hard(_) => push(format!(
                        "requires names vendor {id}, which is not loaded; it comes with a vendor repository or export that this project does not load"
                    )),
                    VendorDep::Optional(opt) => {
                        if let Err(message) =
                            add_absent(&mut absent, vendors, id, &opt.namespace, vendor.id())
                        {
                            push(message);
                        }
                    }
                },
            }
        }
    }
    if let Some(cycle) = crate::build::relations::find_cycle(&edges) {
        let chain: Vec<&str> = cycle.iter().map(|&i| vendors[i].id()).collect();
        out.push(Problem::new(
            codes::E_VENDOR_DEP,
            None,
            vendors[cycle[0]].file(),
            format!(
                "vendors depend on each other in a cycle: {}",
                chain.join(" -> ")
            ),
        ));
    }
    Resolution {
        absent: absent.into_values().collect(),
        plugin_vendor_deps: plugin_deps,
        problems: out,
    }
}

/// Records in `absent` the optional vendor `id` with `namespace` that
/// vendor `declarer` requires and `loaded` does not hold, by the rules that
/// give an absent vendor one identity: one ID has one namespace, one
/// namespace one ID, and no loaded vendor owns the namespace. The message
/// of the rule it breaks otherwise.
pub(crate) fn add_absent(
    absent: &mut BTreeMap<String, AbsentVendor>,
    loaded: &[IndexedVendor],
    id: &str,
    namespace: &str,
    declarer: &str,
) -> Result<(), String> {
    if let Some(other) = absent.get_mut(id) {
        if other.namespace != namespace {
            return Err(format!(
                "requires names absent vendor {id} with namespace {namespace:?}, but vendor {} declares it with namespace {:?}",
                other.declared_by[0], other.namespace
            ));
        }
        if !other.declared_by.iter().any(|v| v == declarer) {
            other.declared_by.push(declarer.to_string());
        }
        return Ok(());
    }
    if let Some(other) = loaded.iter().find(|v| v.manifest.namespace == namespace) {
        return Err(format!(
            "requires names absent vendor {id} with namespace {namespace:?}, which loaded vendor {} owns",
            other.id()
        ));
    }
    if let Some(other) = absent.values().find(|v| v.namespace == namespace) {
        return Err(format!(
            "requires names absent vendor {id} with namespace {namespace:?}, which absent vendor {} also claims",
            other.id
        ));
    }
    absent.insert(
        id.to_string(),
        AbsentVendor {
            id: id.to_string(),
            namespace: namespace.to_string(),
            declared_by: vec![declarer.to_string()],
        },
    );
    Ok(())
}

/// Whether `path` is strictly below directory `dir`.
fn below(path: &str, dir: &str) -> bool {
    path.len() > dir.len() + 1 && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// A member directory or non-root namespace: a feature ID that leaves room
/// for at least one more segment below it.
pub fn is_member_dir(dir: &str) -> bool {
    is_feature_id(dir) && dir.split('/').count() < MAX_FEATURE_ID_DEPTH
}

fn top(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

/// A vendor ID: lower-case letters, digits and '-', starting with a letter
/// or digit.
pub fn is_vendor_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_top_dir_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Whether `wanted` (a `lunar_version`, `X.Y` or `X.Y.Z`) is newer than
/// this lunar; a version that is not one of those forms is not.
pub fn needs_newer_lunar(wanted: &str) -> bool {
    version_parts(wanted)
        .is_some_and(|wanted| wanted > version_parts(LUNAR_VERSION).unwrap_or_default())
}

/// `X.Y` or `X.Y.Z` as three numbers (`Z` = 0 when left out).
fn version_parts(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let mut out = [0; 3];
    for (slot, part) in out.iter_mut().zip(&parts) {
        *slot = part.parse().ok()?;
    }
    Some(out)
}

fn one_line(err: &toml::de::Error) -> String {
    err.to_string().trim_end().to_string()
}

/// The JSON Schema (draft 2020-12) of `vendor.toml` schema 1. It states the
/// same rules as [`VendorManifest`]; the tests keep the two in step.
pub fn json_schema() -> Value {
    let dir_name = "^[A-Za-z0-9_-][A-Za-z0-9._-]*$";
    let segments = MAX_FEATURE_ID_DEPTH - 2;
    let member_dir = format!("^[a-z0-9_]+(/[a-z0-9_]+){{0,{segments}}}$");
    // Names of letters, digits, '.', '_' and '-' joined by '/', none of
    // them '.', '..' or '.git' (crate::plugin::vendor::valid_path).
    let segment = r"(?!(\.|\.\.|\.git)(/|$))[A-Za-z0-9._-]+";
    let plugin_dir = format!("^{segment}(/{segment})*$");
    let member_dir_or_root = format!("^([a-z0-9_]+(/[a-z0-9_]+){{0,{segments}}})?$");
    // One line with a character that is not whitespace, without control
    // characters (char::is_control) or '$': the name titles the generated
    // Kconfig menu.
    let line = r"[^\u0000-\u001F\u007F-\u009F$]";
    let name = format!(r"^{line}*[^\s\u0000-\u001F\u007F-\u009F$]{line}*$");
    let reserved = format!("(^|/)({})(/|$)", MEMBER_RESERVED.join("|"));
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "vendor.toml",
        "description": "Metadata at the root of a LunarKernel vendor repository (schema 1).",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "id", "name", "visibility", "license"],
        "if": {"required": ["namespace"]},
        "then": {"required": ["branches"]},
        "else": {
            "not": {
                "anyOf": FEATURE_KEYS.iter().map(|key| json!({"required": [key]})).collect::<Vec<_>>(),
            },
        },
        "properties": {
            "schema": {
                "description": "Format version of this file.",
                "const": VENDOR_SCHEMA,
            },
            "lunar_version": {
                "description": "The oldest lunar that reads this file (X.Y or X.Y.Z).",
                "type": "string",
                "pattern": "^[0-9]+\\.[0-9]+(\\.[0-9]+)?$",
            },
            "id": {
                "description": "Vendor ID, matched against the vendor list of lunar.toml.",
                "type": "string",
                "pattern": "^[a-z0-9][a-z0-9-]*$",
            },
            "name": {
                "description": "Human-readable name: one line without control characters or '$' (it titles the generated Kconfig menu).",
                "type": "string",
                "minLength": 1,
                "pattern": name,
            },
            "description": {
                "description": "One-sentence description.",
                "type": "string",
            },
            "namespace": {
                "description": "Prefix of the vendor's feature IDs: \"\" for the root vendor, the member directory for a member vendor. Without it the vendor has no features and holds only plugins: it may not write branches, members, skip or vendors.",
                "type": "string",
                "pattern": member_dir_or_root,
            },
            "visibility": {
                "description": "Default visibility of the vendor's features (whether they may be published); a feature's manifest.toml may override it.",
                "enum": ["public", "private"],
            },
            "branches": {
                "description": "[\"*\"] or the kernel branches the vendor serves; required with namespace.",
                "type": "array",
                "minItems": 1,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": "^(\\*|[A-Za-z0-9_][A-Za-z0-9._-]*)$",
                },
            },
            "skip": {
                "description": "Top-level directories that hold no features, besides the reserved .git, include and allow.",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": dir_name,
                    "not": {"enum": RESERVED_TOP},
                },
            },
            "members": {
                "description": "Directories of member vendors in the same repository (root vendor only); each holds its own vendor.toml.",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": member_dir,
                    "not": {"pattern": reserved},
                },
            },
            "requires": {
                "description": "Required vendor IDs, optional dependencies with their namespaces, and vendors without features (features = false, optionally optional = true) whose plugins the vendor uses.",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "oneOf": [
                        {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]*$"},
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["id", "namespace", "optional"],
                            "properties": {
                                "id": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]*$"},
                                "namespace": {"type": "string", "pattern": member_dir_or_root},
                                "optional": {"const": true},
                            },
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["id", "features"],
                            "properties": {
                                "id": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]*$"},
                                "features": {"const": false},
                                "optional": {"const": true},
                            },
                        },
                    ],
                },
            },
            "plugins": {
                "description": "Plugin directories of this vendor, relative to the repository root: inside the member's directory for a member, outside every member's directory for the root vendor; lunar vendor lock locks each with the repository's commit, except one whose name the project's plugin has (project override).",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": plugin_dir,
                },
            },
            "vendors": {
                "description": "Where the vendors of requires that live in other repositories are fetched from. Not supported yet: lunar rejects the key whenever it is present, even as [].",
                "not": {},
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "url", "ref"],
                    "properties": {
                        "id": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]*$"},
                        "url": {"type": "string"},
                        "ref": {"type": "string"},
                    },
                },
            },
            "license": {
                "description": "Default license of the vendor's features.",
                "type": "object",
                "additionalProperties": false,
                "required": ["spdx"],
                "properties": {
                    "spdx": {
                        "description": "SPDX license expression.",
                        "type": "string",
                        "minLength": 1,
                    },
                },
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
schema = 1
lunar_version = "0.1"
id = "lunar"
name = "LunarKernel"
description = "d"
namespace = ""
visibility = "public"
branches = ["*"]
skip = ["prototype", "scripts"]
members = ["oems/xiaomi"]
requires = ["base"]
plugins = ["tools/zram-tune"]
license = { spdx = "GPL-2.0-only" }
"#;

    fn without(key: &str) -> String {
        FULL.lines()
            .filter(|line| !line.starts_with(&format!("{key} ")))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn problems(text: &str) -> Vec<String> {
        VendorManifest::parse(text).unwrap_err()
    }

    #[test]
    fn parses_every_field() {
        let m = VendorManifest::parse(FULL).unwrap();
        assert_eq!(m.id, "lunar");
        assert_eq!(m.visibility, Visibility::Public);
        assert!(m.skips("scripts") && m.skips("allow") && m.skips(".git"));
        // A plugin's data directory, not lunar, gives blocklists/ its meaning.
        assert!(!m.skips("blocklists"));
        assert!(!m.skips("unsafe"));
        assert!(!m.skips("tests"));
    }

    const BETA: &str = r#"{
    id = "lunar-beta",
    namespace = "oems/beta",
    optional = true,
  }"#;

    fn with_deps(text: &str) -> String {
        FULL.replace("requires = [\"base\"]", &format!("requires = [\n{text}\n]"))
    }

    #[test]
    fn optional_entries_validate_and_keep_string_entries() {
        let mixed = with_deps(&format!("  \"base\",\n  {BETA},"));
        let manifest = VendorManifest::parse(&mixed).unwrap();
        assert_eq!(
            manifest.required().collect::<Vec<_>>(),
            ["base", "lunar-beta"]
        );
        assert_eq!(manifest.optional().next().unwrap().namespace, "oems/beta");
        assert_eq!(
            serde_json::to_value(&manifest.requires).unwrap(),
            json!([
                "base", {"id": "lunar-beta", "namespace": "oems/beta", "optional": true}
            ])
        );
        for (from, to, message) in [
            ("id = \"lunar-beta\",", "", "must set id"),
            ("namespace = \"oems/beta\",", "", "must set namespace"),
            ("optional = true,", "", "must set optional"),
            ("true", "false", "hard dependencies are written as strings"),
            (
                "optional = true,",
                "optional = true,\n    extra = true,",
                "unknown key",
            ),
            ("oems/beta", "oems/beta-2", "must set namespace"),
            ("lunar-beta", "Lunar-beta", "not a vendor ID"),
            ("lunar-beta", "base", "more than once"),
            ("lunar-beta", "lunar", "names the vendor itself"),
        ] {
            let errors = problems(&mixed.replace(from, to));
            assert!(
                errors
                    .iter()
                    .any(|m| m.starts_with("requires entry 2 ") && m.contains(message)),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn schema_describes_both_dependency_forms() {
        let schema = json_schema();
        let props = &schema["properties"];
        let forms = props["requires"]["items"]["oneOf"].as_array().unwrap();
        assert_eq!(forms.len(), 3);
        assert_eq!(
            forms[0],
            json!({"type": "string", "pattern": "^[a-z0-9][a-z0-9-]*$"})
        );
        assert_eq!(
            forms[1],
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "namespace", "optional"],
                "properties": {
                    "id": forms[0],
                    "namespace": {"type": "string", "pattern": props["namespace"]["pattern"]},
                    "optional": {"const": true},
                },
            })
        );
        assert_eq!(
            forms[2],
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "features"],
                "properties": {
                    "id": forms[0],
                    "features": {"const": false},
                    "optional": {"const": true},
                },
            })
        );
    }

    #[test]
    fn vendor_set_checks_optional_namespaces_and_cycles() {
        let root = |deps: &str| {
            VendorManifest::parse(&with_deps(deps).replace("oems/xiaomi", "oems/acme")).unwrap()
        };
        let member = |id: &str, ns: &str, deps: &str| {
            let text = with_deps(deps)
                .replacen("id = \"lunar\"", &format!("id = {id:?}"), 1)
                .replacen("namespace = \"\"", &format!("namespace = {ns:?}"), 1);
            text.lines()
                .filter(|line| {
                    !line.starts_with("members")
                        && !line.starts_with("skip")
                        && !line.starts_with("plugins")
                })
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        };
        let set = |root: VendorManifest, members: &[(&str, Vec<u8>)]| {
            let mut root = root;
            root.plugins.clear();
            root.members = members.iter().map(|(dir, _)| dir.to_string()).collect();
            let texts = members
                .iter()
                .map(|(dir, text)| (member_file(dir), text.clone()))
                .collect();
            let VendorSet {
                absent, problems, ..
            } = vendor_set(Some(&root), &texts, &[]);
            assert!(
                problems.iter().all(|p| p.code == codes::E_VENDOR_DEP),
                "{problems:?}"
            );
            (
                absent,
                problems.into_iter().map(|p| p.message).collect::<Vec<_>>(),
            )
        };
        let beta = ("oems/beta", member("lunar-beta", "oems/beta", ""));
        let (absent, problems) = set(root(BETA), std::slice::from_ref(&beta));
        assert!(absent.is_empty() && problems.is_empty(), "{problems:?}");
        let (_, problems) = set(root(&BETA.replace("oems/beta", "oems/other")), &[beta]);
        assert!(
            problems[0].contains("loaded with namespace"),
            "{problems:?}"
        );
        let (absent, problems) = set(root(BETA), &[]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            absent,
            [AbsentVendor {
                id: "lunar-beta".into(),
                namespace: "oems/beta".into(),
                declared_by: vec!["lunar".into()]
            }]
        );
        let (absent, problems) = set(
            root(BETA),
            &[("oems/acme", member("lunar-acme", "oems/acme", BETA))],
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(absent[0].declared_by, ["lunar", "lunar-acme"]);
        assert_eq!(
            absent[0].reason(),
            "vendor lunar-beta is not loaded (optional for vendors lunar, lunar-acme)"
        );
        let opt_root = BETA.replace("lunar-beta", "lunar").replace("oems/beta", "");
        let (_, problems) = set(
            root(BETA),
            &[("oems/beta", member("lunar-beta", "oems/beta", &opt_root))],
        );
        assert!(
            problems[0].contains("lunar -> lunar-beta -> lunar"),
            "{problems:?}"
        );
        for (other, message) in [
            (
                BETA.replace("oems/beta", "oems/other"),
                "declares it with namespace",
            ),
            (BETA.replace("lunar-beta", "lunar-gamma"), "also claims"),
            (
                BETA.replace("lunar-beta", "lunar-gamma")
                    .replace("oems/beta", ""),
                "loaded vendor lunar owns",
            ),
        ] {
            let (_, problems) = set(
                root(BETA),
                &[("oems/acme", member("lunar-acme", "oems/acme", &other))],
            );
            assert!(problems.iter().any(|m| m.contains(message)), "{problems:?}");
        }
    }

    #[test]
    fn schema_matches_the_struct() {
        let schema = json_schema();
        let properties: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        // Every documented key is accepted, and the file without it parses
        // exactly when the schema does not require it.
        for key in &properties {
            // vendors is documented, but rejected whenever it is present.
            if *key == "vendors" {
                assert!(!required.contains(key));
                continue;
            }
            assert!(
                FULL.contains(&format!("\n{key} ")),
                "{key} missing from FULL"
            );
            let parsed = VendorManifest::parse(&without(key));
            // Without namespace the vendor has no features, and FULL's
            // branches, members and skip are errors; without branches a
            // vendor with features is incomplete (the schema's if/then).
            let conditional = matches!(*key, "namespace" | "branches");
            assert_eq!(
                parsed.is_err(),
                required.contains(key) || conditional,
                "{key}"
            );
        }
        assert_eq!(schema["if"], json!({"required": ["namespace"]}));
        assert_eq!(schema["then"], json!({"required": ["branches"]}));
        let refused: Vec<&str> = schema["else"]["not"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["required"][0].as_str().unwrap())
            .collect();
        assert_eq!(refused, FEATURE_KEYS);
        // Every key of the struct is documented.
        let value = serde_json::to_value(VendorManifest::parse(FULL).unwrap()).unwrap();
        for key in value.as_object().unwrap().keys() {
            assert!(
                properties.contains(&key.as_str()),
                "{key} not in the schema"
            );
        }
        assert!(problems(&format!("{FULL}external = []\n"))[0].contains("unknown field"));
        // The schema refuses what the checks refuse in name and members.
        let name = schema["properties"]["name"]["pattern"].as_str().unwrap();
        assert!(name.contains("$]") && name.contains(r"\u0000-\u001F\u007F-\u009F"));
        let reserved = schema["properties"]["members"]["items"]["not"]["pattern"]
            .as_str()
            .unwrap();
        for dir in MEMBER_RESERVED {
            assert!(reserved.contains(dir), "{reserved}");
        }
    }

    /// The vendor.toml of a vendor without features.
    const PLUGINS_ONLY: &str = r#"
schema = 1
id = "extras"
name = "Extras"
visibility = "public"
plugins = ["publish"]
license = { spdx = "Apache-2.0" }
"#;

    #[test]
    fn a_vendor_without_namespace_has_no_features_and_writes_no_feature_keys() {
        let manifest = VendorManifest::parse(PLUGINS_ONLY).unwrap();
        assert!(!manifest.has_features());
        assert_eq!(manifest.plugins, ["publish"]);
        assert!(VendorManifest::parse(FULL).unwrap().has_features());
        for (key, value) in [
            ("branches", "[\"*\"]"),
            ("members", "[\"oems/x\"]"),
            ("skip", "[\"scripts\"]"),
            ("vendors", "[]"),
        ] {
            let text = PLUGINS_ONLY.replace("plugins =", &format!("{key} = {value}\nplugins ="));
            assert_eq!(
                problems(&text),
                [format!(
                    "{key} is only for a vendor with features: without namespace, the vendor holds only plugins"
                )],
                "{key}"
            );
        }
        for key in ["id", "name", "visibility", "license"] {
            let text: String = PLUGINS_ONLY
                .lines()
                .filter(|line| !line.starts_with(&format!("{key} ")))
                .map(|line| format!("{line}\n"))
                .collect();
            assert!(problems(&text)[0].contains("missing field"), "{key}");
        }
        // A vendor with features still needs branches.
        assert_eq!(problems(&without("branches")), ["missing field `branches`"]);
    }

    #[test]
    fn requires_entries_without_features_take_only_features_false() {
        let deps = |entry: &str| {
            PLUGINS_ONLY.replace(
                "plugins =",
                &format!("requires = [\n  {entry},\n]\nplugins ="),
            )
        };
        let hard = VendorManifest::parse(&deps("{ id = \"tools\", features = false }")).unwrap();
        let optional = VendorManifest::parse(&with_deps(
            "  \"base\",\n  { id = \"tools\", features = false, optional = true },",
        ))
        .unwrap();
        assert_eq!(
            hard.plugin_vendors()
                .map(|d| (&d.id[..], d.optional))
                .collect::<Vec<_>>(),
            [("tools", false)]
        );
        assert_eq!(
            optional
                .plugin_vendors()
                .map(|d| (&d.id[..], d.optional))
                .collect::<Vec<_>>(),
            [("tools", true)]
        );
        // They are no dependency on features.
        assert_eq!(optional.required().collect::<Vec<_>>(), ["base"]);
        assert_eq!(optional.optional().count(), 0);
        assert_eq!(
            serde_json::to_value(&optional.requires).unwrap(),
            json!(["base", {"id": "tools", "features": false, "optional": true}])
        );
        for (entry, message) in [
            (
                "{ id = \"tools\", features = true }",
                "has features = true: drop features; vendors with features are the default",
            ),
            (
                "{ id = \"tools\", features = false, namespace = \"\" }",
                "has features = false and namespace; a vendor without features has no namespace",
            ),
            (
                "{ id = \"tools\", features = false, optional = false }",
                "has optional other than true",
            ),
            (
                "{ id = \"tools\", features = \"no\" }",
                "must set features = false",
            ),
            ("{ features = false }", "must set id"),
            ("{ id = \"tools\", features = false, x = 1 }", "unknown key"),
        ] {
            let errors = problems(&deps(entry));
            assert_eq!(errors.len(), 1, "{entry}: {errors:?}");
            assert!(errors[0].contains(message), "{entry}: {errors:?}");
        }
    }

    #[test]
    fn a_vendor_set_records_vendors_without_features_and_refuses_one_without_namespace() {
        let texts = BTreeMap::new();
        // A repository whose root vendor has no features is no vendor
        // source.
        let set = vendor_set(
            Some(&VendorManifest::parse(PLUGINS_ONLY).unwrap()),
            &texts,
            &[],
        );
        assert_eq!(set.problems.len(), 1);
        assert_eq!(set.problems[0].code, codes::E_VENDOR);
        assert_eq!(set.problems[0].message, NOT_A_VENDOR_SOURCE);
        assert!(set.vendors.is_empty());
        // features = false entries are recorded, not absent vendors and no
        // edges of the cycle check.
        let root = with_deps(
            "  { id = \"tools\", features = false },\n  { id = \"extra\", features = false, optional = true },",
        )
        .replace("members = [\"oems/xiaomi\"]\n", "");
        let set = vendor_set(Some(&VendorManifest::parse(&root).unwrap()), &texts, &[]);
        assert!(set.problems.is_empty(), "{:?}", set.problems);
        assert!(set.absent.is_empty());
        assert_eq!(
            set.plugin_vendor_deps,
            [
                PluginVendorDep {
                    id: "tools".into(),
                    optional: false,
                    declared_by: "lunar".into(),
                },
                PluginVendorDep {
                    id: "extra".into(),
                    optional: true,
                    declared_by: "lunar".into(),
                },
            ]
        );
        // One naming a vendor of the repository, and a member without
        // namespace.
        let member = |text: &str| {
            BTreeMap::from([(
                "oems/xiaomi/vendor.toml".to_string(),
                text.as_bytes().to_vec(),
            )])
        };
        let root = with_deps("  { id = \"lunar-xiaomi\", features = false },");
        let xiaomi = FULL
            .replace("id = \"lunar\"", "id = \"lunar-xiaomi\"")
            .replace("namespace = \"\"", "namespace = \"oems/xiaomi\"")
            .replace("skip = [\"prototype\", \"scripts\"]\n", "")
            .replace("members = [\"oems/xiaomi\"]\n", "")
            .replace("requires = [\"base\"]\n", "")
            .replace("plugins = [\"tools/zram-tune\"]\n", "");
        let set = vendor_set(
            Some(&VendorManifest::parse(&root).unwrap()),
            &member(&xiaomi),
            &[],
        );
        let messages: Vec<&str> = set.problems.iter().map(|p| p.message.as_str()).collect();
        assert_eq!(
            messages,
            ["vendor lunar-xiaomi is in this repository and has features; drop features = false"]
        );
        assert_eq!(set.problems[0].code, codes::E_VENDOR_DEP);
        let featureless = xiaomi
            .replace("namespace = \"oems/xiaomi\"\n", "")
            .replace("branches = [\"*\"]\n", "");
        let set = vendor_set(
            Some(&VendorManifest::parse(FULL).unwrap()),
            &member(&featureless),
            &[],
        );
        assert!(
            set.problems
                .iter()
                .any(|p| p.message.contains("a member vendor has features")),
            "{:?}",
            set.problems
        );
    }

    /// The problems of a repository whose root vendor is FULL with `id` and
    /// `namespace` (set after parsing, past the checks of the file itself)
    /// and whose members are `members`, each a directory with a vendor
    /// `<id>-<n>` whose namespace is its directory.
    fn repository_problems(id: &str, namespace: &str, members: &[&str]) -> Vec<Problem> {
        let mut root = VendorManifest::parse(FULL).unwrap();
        root.id = id.to_string();
        root.namespace = namespace.to_string();
        root.requires.clear();
        root.plugins.clear();
        root.members = members.iter().map(|dir| dir.to_string()).collect();
        let texts = members
            .iter()
            .enumerate()
            .map(|(n, dir)| {
                let text = FULL
                    .replace("id = \"lunar\"", &format!("id = \"{id}-{n}\""))
                    .replace("namespace = \"\"", &format!("namespace = {dir:?}"))
                    .replace("skip = [\"prototype\", \"scripts\"]\n", "")
                    .replace("members = [\"oems/xiaomi\"]\n", "")
                    .replace("requires = [\"base\"]\n", "")
                    .replace("plugins = [\"tools/zram-tune\"]\n", "");
                (member_file(dir), text.into_bytes())
            })
            .collect();
        vendor_set(Some(&root), &texts, &[]).problems
    }

    fn assert_one_ns_problem(problems: &[Problem], message: &str) {
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].code, codes::E_VENDOR_NS);
        assert!(problems[0].message.contains(message), "{problems:?}");
    }

    #[test]
    fn the_lunar_vendor_owns_the_root_namespace() {
        assert!(repository_problems("lunar", "", &[]).is_empty());
        assert_one_ns_problem(
            &repository_problems("lunar", "x", &[]),
            "the lunar vendor owns the root namespace \"\"",
        );
    }

    #[test]
    fn another_root_with_features_does_not_own_the_root_namespace() {
        assert_one_ns_problem(
            &repository_problems("acme", "", &[]),
            "set namespace = \"<name>\" and put its features below <name>/",
        );
    }

    #[test]
    fn another_root_with_features_owns_one_top_level_name() {
        for name in ["acme", "acme_2"] {
            let found = repository_problems("acme", name, &[]);
            assert!(found.is_empty(), "{name}: {found:?}");
        }
        for name in ["a/b", "Acme", "acme-x"] {
            assert_one_ns_problem(
                &repository_problems("acme", name, &[]),
                "must be one top-level name",
            );
        }
    }

    #[test]
    fn another_root_with_features_cannot_own_a_reserved_name() {
        for name in ["include", "allow", "hw", "tests"] {
            assert_one_ns_problem(
                &repository_problems("acme", name, &[]),
                "a directory name the build gives a meaning",
            );
        }
    }

    #[test]
    fn another_root_with_features_cannot_own_the_lunar_directory() {
        assert_one_ns_problem(
            &repository_problems("acme", "lunar", &[]),
            "lunar/ is the kernel directory of every feature",
        );
    }

    #[test]
    fn members_of_another_root_lie_below_its_namespace() {
        let found = repository_problems("acme", "acme", &["acme/x"]);
        assert!(found.is_empty(), "{found:?}");
        for dir in ["other/x", "acme"] {
            let found = repository_problems("acme", "acme", &[dir]);
            assert_one_ns_problem(
                &found,
                &format!(
                    "members entry {dir} lies outside acme/, the namespace of the root vendor acme"
                ),
            );
        }
        // lunar's members lie anywhere outside the reserved directories.
        let found = repository_problems("lunar", "", &["oems/x", "other/y"]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn vendor_set_is_vendors_of_then_resolve() {
        let root = with_deps(
            "  \"lunar-beta\",\n  { id = \"lunar-gamma\", namespace = \"oems/gamma\", optional = true },\n  { id = \"tools\", features = false },",
        )
        .replace("members = [\"oems/xiaomi\"]", "members = [\"oems/beta\"]")
        .replace("plugins = [\"tools/zram-tune\"]\n", "");
        let beta = FULL
            .replace("id = \"lunar\"", "id = \"lunar-beta\"")
            .replace("namespace = \"\"", "namespace = \"oems/beta\"")
            .replace("skip = [\"prototype\", \"scripts\"]\n", "")
            .replace("members = [\"oems/xiaomi\"]\n", "")
            .replace("requires = [\"base\"]", "requires = [\"lunar\"]")
            .replace("plugins = [\"tools/zram-tune\"]\n", "");
        let root = VendorManifest::parse(&root).unwrap();
        let texts = BTreeMap::from([(member_file("oems/beta"), beta.into_bytes())]);
        let paths = ["stray/vendor.toml".to_string()];
        let set = vendor_set(Some(&root), &texts, &paths);
        let found = vendors_of(Some(&root), &texts, &paths);
        assert!(found.absent.is_empty() && found.plugin_vendor_deps.is_empty());
        let resolution = resolve(&found.vendors);
        let mut problems = found.problems;
        problems.extend(resolution.problems);
        assert_eq!(set.vendors, found.vendors);
        assert_eq!(set.absent, resolution.absent);
        assert_eq!(set.plugin_vendor_deps, resolution.plugin_vendor_deps);
        assert_eq!(set.problems, problems);
        // The fixture has each kind of finding.
        assert_eq!(set.vendors.len(), 2);
        assert_eq!(set.absent.len(), 1);
        assert_eq!(set.plugin_vendor_deps.len(), 1);
        assert!(
            set.problems
                .iter()
                .any(|p| p.message.contains("lunar -> lunar-beta -> lunar")),
            "{:?}",
            set.problems
        );
        assert!(
            set.problems.iter().any(|p| p.code == codes::E_VENDOR_NS),
            "{:?}",
            set.problems
        );
    }

    #[test]
    fn rejects_other_schemas() {
        let text = FULL.replace("schema = 1", "schema = 2\nexternal = []");
        assert!(problems(&text)[0].contains("unsupported schema 2"));
        assert!(problems(&without("schema"))[0].contains("missing schema"));
    }

    #[test]
    fn lunar_version_is_checked() {
        let newer = FULL.replace("\"0.1\"", "\"999.0\"\nexternal = []");
        assert!(problems(&newer)[0].contains("needs lunar 999.0 or newer"));
        let bad = FULL.replace("\"0.1\"", "\"one\"");
        assert!(problems(&bad)[0].contains("must look like"));
        assert_eq!(version_parts("0.1"), Some([0, 1, 0]));
        assert_eq!(version_parts("1.2.3"), Some([1, 2, 3]));
        assert_eq!(version_parts("1"), None);
    }

    #[test]
    fn rejects_reserved_and_bad_skip_entries() {
        let text = FULL.replace("\"prototype\"", "\"allow\"");
        assert_eq!(
            problems(&text),
            ["skip lists \"allow\", which builds always skip; remove it"]
        );
        for bad in ["\".github\"", "\"a/b\"", "\"\"", "\"scripts\""] {
            let text = FULL.replace("\"prototype\"", bad);
            assert_eq!(problems(&text).len(), 1, "{bad}");
        }
    }

    #[test]
    fn checks_members_and_requires() {
        for (from, to) in [
            ("[\"oems/xiaomi\"]", "[\"oems/Xiaomi\"]"),
            ("[\"oems/xiaomi\"]", "[\"a/b/c/d/e/f\"]"),
            ("[\"oems/xiaomi\"]", "[\"oems/x\", \"oems/x\"]"),
            ("[\"oems/xiaomi\"]", "[\"scripts/x\"]"),
            ("[\"oems/xiaomi\"]", "[\"include/x\"]"),
            // A member cannot take over the drivers or fixtures of a vendor.
            ("[\"oems/xiaomi\"]", "[\"hw/platform\"]"),
            ("[\"oems/xiaomi\"]", "[\"tests/x\"]"),
            ("[\"oems/xiaomi\"]", "[\"oems/xiaomi/hw\"]"),
            ("[\"base\"]", "[\"lunar\"]"),
            ("[\"base\"]", "[\"Base\"]"),
            ("[\"base\"]", "[\"base\", \"base\"]"),
        ] {
            let text = FULL.replace(from, to);
            assert_eq!(problems(&text).len(), 1, "{to}: {:?}", problems(&text));
        }
    }

    #[test]
    fn checks_plugin_directories() {
        let m = VendorManifest::parse(FULL).unwrap();
        assert_eq!(m.plugins, ["tools/zram-tune"]);
        for bad in [
            "\"../x\"",
            "\"/x\"",
            "\"a//b\"",
            "\".git/x\"",
            "\"tools/zram-tune\", \"tools/zram-tune\"",
        ] {
            let text = FULL.replace("\"tools/zram-tune\"", bad);
            assert_eq!(problems(&text).len(), 1, "{bad}: {:?}", problems(&text));
        }
    }

    #[test]
    fn a_member_lists_plugins_inside_its_directory_and_the_root_outside_every_member() {
        let root = |plugins: &str| {
            VendorManifest::parse(&format!(
                "schema = 1\nid = \"lunar\"\nname = \"L\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nmembers = [\"oems/x\"]\nplugins = [{plugins}]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
            ))
            .unwrap()
        };
        let member = |plugins: &str| {
            format!(
                "schema = 1\nid = \"lunar-x\"\nname = \"X\"\nnamespace = \"oems/x\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = [\"lunar\"]\nplugins = [{plugins}]\n\n[license]\nspdx = \"GPL-2.0-only\"\n"
            )
        };
        let set = |root_plugins: &str, member_plugins: &str| {
            let texts = BTreeMap::from([(
                "oems/x/vendor.toml".to_string(),
                member(member_plugins).into_bytes(),
            )]);
            let manifest = root(root_plugins);
            let VendorSet {
                vendors, problems, ..
            } = vendor_set(Some(&manifest), &texts, &[]);
            let dirs: Vec<(String, String)> = plugin_dirs(&vendors)
                .into_iter()
                .map(|(v, p)| (v.id().to_string(), p.to_string()))
                .collect();
            (
                dirs,
                problems.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            )
        };
        let (dirs, problems) = set("\"plugins/a\"", "\"oems/x/plugins/b\"");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            dirs,
            [
                ("lunar".to_string(), "plugins/a".to_string()),
                ("lunar-x".to_string(), "oems/x/plugins/b".to_string()),
            ]
        );
        let (_, problems) = set("", "\"plugins/b\"");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("lies outside the member's directory oems/x")),
            "{problems:?}"
        );
        let (_, problems) = set("\"oems/x/plugins/a\"", "");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("lies inside the member lunar-x")),
            "{problems:?}"
        );
        // A directory that only shares the prefix is not the member's.
        let (_, problems) = set("\"oems/xy/a\"", "");
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn vendors_is_read_but_not_supported_yet() {
        let with = |line: &str| FULL.replace("\nlicense", &format!("\n{line}\nlicense"));
        let text = with(
            "vendors = [{ id = \"base\", url = \"https://example.com/base\", ref = \"main\" }]",
        );
        let found = problems(&text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("vendors (base) is not supported yet"),
            "{found:?}"
        );
        // Present but empty is rejected too.
        let found = problems(&with("vendors = []"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("vendors is not supported yet"),
            "{found:?}"
        );
        // The format is checked first.
        let text = with("vendors = [{ id = \"base\" }]");
        assert!(
            problems(&text)[0].contains("missing field"),
            "{:?}",
            problems(&text)
        );
    }

    #[test]
    fn checks_ids_branches_and_namespace() {
        let text = FULL
            .replace("\"lunar\"", "\"Lunar\"")
            .replace("[\"*\"]", "[\"*\", \"android14-6.1\"]")
            .replace("namespace = \"\"", "namespace = \"oems/X\"");
        let found = problems(&text);
        assert_eq!(found.len(), 3, "{found:?}");
        let member = FULL.replace("namespace = \"\"", "namespace = \"oems/x\"");
        assert!(VendorManifest::parse(&member).is_ok());
        assert!(problems(&FULL.replace("[\"*\"]", "[]"))[0].contains("must not be empty"));
        let twice = FULL.replace("[\"*\"]", "[\"android14-6.1\", \"android14-6.1\"]");
        assert!(problems(&twice)[0].contains("more than once"));
        // The name is the title of the generated Kconfig menu: one line, and
        // nothing Kconfig would expand.
        for bad in ["Lunar\\nconfig X", "Lunar\\tKernel", "Lunar $(shell,id)"] {
            let found = problems(&FULL.replace("\"LunarKernel\"", &format!("\"{bad}\"")));
            assert_eq!(found.len(), 1, "{bad}: {found:?}");
            assert!(found[0].contains("one line"), "{found:?}");
        }
    }
}
