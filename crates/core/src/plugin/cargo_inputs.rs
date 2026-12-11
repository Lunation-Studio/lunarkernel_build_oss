// SPDX-License-Identifier: Apache-2.0
//! Whether every Cargo build input of a plugin directory lies inside it.
//!
//! lunar extracts only the plugin directory of a locked commit and builds the
//! plugin there, and the content key covers only that directory. A
//! `Cargo.toml` that reaches out of it (a `path` dependency, a workspace root,
//! a build script, a target source) would build from files that neither the
//! extraction nor the key sees. [`outside_inputs`] names each such input by
//! file and key, so that `vendor lock` and discovery can report it early.
//!
//! A path is inside only when it stays inside both lexically (`..` taken as
//! written) and on disk (each symbolic link followed): the directory comes
//! from a commit, and a link in it may point anywhere.
//!
//! A package governed by a workspace (`workspace = true` inheritance) must be
//! a member of a workspace whose root is inside the directory. Membership
//! follows Cargo: `package.workspace` when set, otherwise the nearest
//! `[workspace]` upward, stopping at the plugin directory; its members are the
//! root package, `members` (globs) and the path dependencies inside the
//! workspace directory, less `exclude`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use toml::{Table, Value};

const MANIFEST: &str = "Cargo.toml";

/// Top-level entries the content key skips but a build would see.
const FORBIDDEN_TOP_LEVEL: &[&str] = &["target", ".git"];

/// Dependency tables of a manifest, and of each `[target.<cfg>]` table.
const DEPENDENCY_TABLES: &[&str] = &[
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// Target tables with a `path`: `[lib]` is one table, the others arrays.
const TARGET_ARRAYS: &[&str] = &["bin", "example", "test", "bench"];

/// Target sources Cargo finds without a key, relative to the package.
const IMPLICIT_SOURCES: &[(&str, &str)] = &[
    ("lib.path", "src/lib.rs"),
    ("bin.path", "src/main.rs"),
    ("bin.path", "src/bin"),
    ("example.path", "examples"),
    ("test.path", "tests"),
    ("bench.path", "benches"),
];

/// The longest `members` or `exclude` pattern that is expanded, in bytes
/// (`PATH_MAX`): a longer one names no path the kernel can look up, and
/// expanding it would copy its prefix once for each component.
const MAX_PATTERN: usize = 4096;

/// One build input outside the plugin directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CargoInputProblem {
    /// The file or entry, relative to the plugin directory.
    pub(crate) file: PathBuf,
    /// The key in `file` (`dependencies.foo.path`); empty for an entry.
    pub(crate) key: String,
    /// What is wrong, as the end of a sentence.
    pub(crate) detail: String,
}

impl fmt::Display for CargoInputProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            write!(f, "{}: {}", self.file.display(), self.detail)
        } else {
            write!(f, "{}: {} {}", self.file.display(), self.key, self.detail)
        }
    }
}

/// The problems of the plugin directory `dir`: every `Cargo.toml` in it with
/// a build input outside it, a package that inherits from a workspace whose
/// root is not inside it, and a top-level `target` or `.git` entry. Sorted;
/// empty when the directory is self-contained.
pub(crate) fn outside_inputs(dir: &Path) -> Result<Vec<CargoInputProblem>> {
    let root = fs::canonicalize(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    let mut check = Check {
        root,
        manifests: BTreeMap::new(),
        problems: BTreeSet::new(),
    };
    for name in FORBIDDEN_TOP_LEVEL {
        if lstat(&check.root.join(name)).is_ok() {
            check.problems.insert(CargoInputProblem {
                file: PathBuf::from(name),
                key: String::new(),
                detail: "must not be in a plugin directory: the build would see it".to_string(),
            });
        }
    }
    check.collect(&check.root.clone(), true)?;
    let dirs: Vec<PathBuf> = check.manifests.keys().cloned().collect();
    for dir in &dirs {
        check.paths(dir);
    }
    let members: BTreeMap<PathBuf, BTreeSet<PathBuf>> = dirs
        .iter()
        .filter(|dir| check.manifests[*dir].get("workspace").is_some())
        .map(|dir| (dir.clone(), check.members(dir)))
        .collect();
    for dir in &dirs {
        check.inheritance(dir, &members);
    }
    Ok(check.problems.into_iter().collect())
}

/// What the locked commit's tree holds for a plugin directory, read from
/// the tree itself rather than from an export, which `export-ignore` can
/// thin out.
#[derive(Debug, Default)]
pub(crate) struct LockedEntries {
    /// A top-level `target` or `.git` of the directory.
    pub(crate) problems: Vec<CargoInputProblem>,
}

/// The [`LockedEntries`] of the plugin directory `path` (from the root of
/// the repository) in `listing`, the output of `git ls-tree -r -z
/// --full-tree <commit> -- <path>`.
pub(crate) fn locked_entries(listing: &[u8], path: &str) -> Result<LockedEntries> {
    let prefix = format!("{}/", path.trim_end_matches('/'));
    let mut out = LockedEntries::default();
    let mut forbidden = BTreeSet::new();
    for entry in crate::infra::git::tree_entries(listing) {
        let (_, entry_path) = entry?;
        let entry_path = String::from_utf8_lossy(entry_path);
        let Some(inside) = entry_path.strip_prefix(&prefix) else {
            continue;
        };
        let top = inside.split('/').next().unwrap_or(inside);
        if FORBIDDEN_TOP_LEVEL.contains(&top) {
            forbidden.insert(top.to_string());
        }
    }
    out.problems = forbidden
        .into_iter()
        .map(|name| CargoInputProblem {
            file: PathBuf::from(name),
            key: String::new(),
            detail: "must not be in a plugin directory: the build would see it".to_string(),
        })
        .collect();
    Ok(out)
}

struct Check {
    /// The plugin directory, canonical.
    root: PathBuf,
    /// Each manifest by its directory (below `root`, without links).
    manifests: BTreeMap<PathBuf, Table>,
    problems: BTreeSet<CargoInputProblem>,
}

impl Check {
    fn problem(&mut self, dir: &Path, key: impl Into<String>, detail: impl Into<String>) {
        let file = dir.join(MANIFEST);
        let file = file.strip_prefix(&self.root).unwrap_or(&file).to_path_buf();
        self.problems.insert(CargoInputProblem {
            file,
            key: key.into(),
            detail: detail.into(),
        });
    }

    /// Reads every `Cargo.toml` below `dir` without following links to
    /// directories.
    fn collect(&mut self, dir: &Path, top: bool) -> Result<()> {
        let entries =
            fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
        let mut entries = entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("cannot read {}", dir.display()))?;
        entries.sort();
        for path in entries {
            let name = path.file_name().unwrap_or_default();
            if top && FORBIDDEN_TOP_LEVEL.iter().any(|f| name == *f) {
                continue;
            }
            let metadata =
                lstat(&path).with_context(|| format!("cannot inspect {}", path.display()))?;
            if metadata.is_dir() {
                self.collect(&path, false)?;
            } else if name == MANIFEST {
                if metadata.is_symlink() && !self.inside_on_disk(&path) {
                    self.problem(dir, "", "is a link out of the plugin directory");
                    continue;
                }
                let parsed = fs::read_to_string(&path)
                    .map_err(|err| err.to_string())
                    .and_then(|text| text.parse::<Table>().map_err(|err| err.to_string()));
                match parsed {
                    Ok(table) => {
                        self.manifests.insert(dir.to_path_buf(), table);
                    }
                    Err(err) => self.problem(dir, "", format!("cannot be read: {err}")),
                }
            }
        }
        Ok(())
    }

    /// Whether `path` stays below the plugin directory, lexically and with
    /// every link followed.
    fn inside(&self, path: &Path) -> bool {
        lexical(path).is_some_and(|p| p.starts_with(&self.root)) && self.inside_on_disk(path)
    }

    fn inside_on_disk(&self, path: &Path) -> bool {
        physical(&self.root, path).is_some_and(|p| p.starts_with(&self.root))
    }

    /// Checks a path value of the manifest in `dir`.
    fn path_value(&mut self, dir: &Path, key: String, value: Option<&Value>) {
        let Some(value) = value else { return };
        let Some(text) = value.as_str() else {
            self.problem(dir, key, "is not a string");
            return;
        };
        if !self.inside(&dir.join(text)) {
            self.problem(
                dir,
                key,
                format!("({text}) is outside the plugin directory"),
            );
        }
    }

    /// Every path key of the manifest in `dir`.
    fn paths(&mut self, dir: &Path) {
        let manifest = self.manifests[dir].clone();
        for name in ["package", "project"] {
            let Some(package) = manifest.get(name).and_then(Value::as_table) else {
                continue;
            };
            self.path_value(dir, format!("{name}.workspace"), package.get("workspace"));
            match package.get("build") {
                Some(Value::Boolean(_)) => {}
                build => self.path_value(dir, format!("{name}.build"), build),
            }
            if package.get("build").is_none() {
                self.implicit(dir, "package.build", "build.rs");
            }
            for (key, path) in IMPLICIT_SOURCES {
                self.implicit(dir, key, path);
            }
        }
        for (key, _, entry) in dependency_entries(&manifest) {
            self.path_value(dir, format!("{key}.path"), entry.get("path"));
        }
        if let Some(workspace) = manifest.get("workspace").and_then(Value::as_table) {
            if let Some(deps) = workspace.get("dependencies").and_then(Value::as_table) {
                for (name, entry) in deps {
                    if let Some(entry) = entry.as_table() {
                        let key = format!("workspace.dependencies.{}.path", quoted(name));
                        self.path_value(dir, key, entry.get("path"));
                    }
                }
            }
            for field in ["members", "exclude"] {
                for (i, pattern) in strings(workspace.get(field)).into_iter().enumerate() {
                    let key = format!("workspace.{field}[{i}]");
                    match pattern {
                        Some(pattern) => self.pattern(dir, key, &pattern),
                        None => self.problem(dir, key, "is not a string"),
                    }
                }
            }
        }
        if let Some(patch) = manifest.get("patch").and_then(Value::as_table) {
            for (source, crates) in patch {
                for (name, entry) in crates.as_table().into_iter().flatten() {
                    if let Some(entry) = entry.as_table() {
                        let key = format!("patch.{}.{}.path", quoted(source), quoted(name));
                        self.path_value(dir, key, entry.get("path"));
                    }
                }
            }
        }
        if let Some(replace) = manifest.get("replace").and_then(Value::as_table) {
            for (spec, entry) in replace {
                if let Some(entry) = entry.as_table() {
                    let key = format!("replace.{}.path", quoted(spec));
                    self.path_value(dir, key, entry.get("path"));
                }
            }
        }
        if let Some(lib) = manifest.get("lib").and_then(Value::as_table) {
            self.path_value(dir, "lib.path".to_string(), lib.get("path"));
        }
        for kind in TARGET_ARRAYS {
            let targets = manifest.get(*kind).and_then(Value::as_array);
            for (i, target) in targets.into_iter().flatten().enumerate() {
                if let Some(target) = target.as_table() {
                    self.path_value(dir, format!("{kind}[{i}].path"), target.get("path"));
                }
            }
        }
    }

    /// A source Cargo uses without a key, when it exists.
    fn implicit(&mut self, dir: &Path, key: &str, path: &str) {
        let full = dir.join(path);
        if lstat(&full).is_ok() && !self.inside(&full) {
            self.problem(
                dir,
                key,
                format!("(default {path}) is a link out of the plugin directory"),
            );
        }
    }

    /// Whether a `members` or `exclude` pattern of the workspace in `dir`
    /// may be expanded at all: at most [`MAX_PATTERN`] bytes, relative,
    /// with its literal part inside the plugin directory and no `..` after
    /// a glob. Checked before any expansion, so that a pattern naming a
    /// directory outside is never walked.
    fn admissible(&self, dir: &Path, pattern: &str) -> bool {
        if pattern.len() > MAX_PATTERN {
            return false;
        }
        let (literal, glob) = split_glob(pattern);
        !Path::new(pattern).has_root()
            && self.inside(&dir.join(&literal))
            && !glob.iter().any(|c| c == "..")
    }

    /// Checks a `members` or `exclude` pattern of the workspace in `dir`:
    /// whether it is admissible, and each directory it matches.
    fn pattern(&mut self, dir: &Path, key: String, pattern: &str) {
        if pattern.len() > MAX_PATTERN {
            self.problem(dir, key, format!("is longer than {MAX_PATTERN} bytes"));
            return;
        }
        if !self.admissible(dir, pattern) {
            self.problem(
                dir,
                key,
                format!("({pattern}) is outside the plugin directory"),
            );
            return;
        }
        if let Err(found) = expand(&self.root, dir, pattern) {
            self.problem(
                dir,
                key,
                format!(
                    "({pattern}) matches {} outside the plugin directory",
                    found.display()
                ),
            );
        }
    }

    /// The members of the workspace whose root is in `root`, as resolved
    /// directories inside the plugin directory.
    fn members(&self, root: &Path) -> BTreeSet<PathBuf> {
        let manifest = &self.manifests[root];
        let workspace = manifest.get("workspace").and_then(Value::as_table);
        let field = |name| {
            strings(workspace.and_then(|w| w.get(name)))
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        // Only admissible patterns, as for `members`: a rejected one is
        // never resolved.
        let exclude: Vec<PathBuf> = field("exclude")
            .iter()
            .filter(|pattern| self.admissible(root, pattern))
            .flat_map(|path| {
                let path = root.join(path);
                [lexical(&path), physical(&self.root, &path)]
            })
            .flatten()
            .collect();
        let excluded = |path: &Path| exclude.iter().any(|e| path.starts_with(e));
        // As in Cargo, `exclude` drops what a glob matched, not a member
        // listed by its path.
        // Only admissible patterns: [`Check::pattern`] reports the others.
        let explicit: BTreeSet<PathBuf> = field("members")
            .iter()
            .filter(|pattern| self.admissible(root, pattern))
            .flat_map(|pattern| {
                let listed = !is_glob(pattern);
                expand(&self.root, root, pattern)
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |path| (listed, path))
            })
            .filter(|(_, path)| self.inside(path))
            .filter_map(|(listed, path)| Some((listed, physical(&self.root, &path)?)))
            .filter(|(listed, path)| *listed || !excluded(path))
            .map(|(_, path)| path)
            .collect();
        let shared: BTreeMap<&str, PathBuf> = workspace
            .and_then(|w| w.get("dependencies"))
            .and_then(Value::as_table)
            .into_iter()
            .flatten()
            .filter_map(|(name, entry)| {
                let path = entry.get("path")?.as_str()?;
                Some((name.as_str(), root.join(path)))
            })
            .collect();
        let mut members = explicit.clone();
        let mut queue: VecDeque<PathBuf> = explicit.into_iter().collect();
        if manifest.get("package").is_some() {
            members.insert(root.to_path_buf());
            queue.push_back(root.to_path_buf());
        }
        while let Some(member) = queue.pop_front() {
            let Some(table) = self.manifests.get(&member) else {
                continue;
            };
            for (_, name, entry) in dependency_entries(table) {
                let path = match entry.get("path").and_then(Value::as_str) {
                    Some(path) => member.join(path),
                    None if entry.get("workspace").and_then(Value::as_bool) == Some(true) => {
                        match shared.get(name) {
                            Some(path) => path.clone(),
                            None => continue,
                        }
                    }
                    None => continue,
                };
                if !self.inside(&path) {
                    continue;
                }
                let Some(path) = physical(&self.root, &path) else {
                    continue;
                };
                if path.starts_with(root) && !excluded(&path) && members.insert(path.clone()) {
                    queue.push_back(path);
                }
            }
        }
        members
    }

    /// Reports each `workspace = true` of the package in `dir` unless a
    /// workspace root inside the plugin directory has it as a member.
    fn inheritance(&mut self, dir: &Path, members: &BTreeMap<PathBuf, BTreeSet<PathBuf>>) {
        let manifest = &self.manifests[dir];
        let Some(package) = manifest.get("package").and_then(Value::as_table) else {
            return;
        };
        let inherited = inherited_keys(manifest);
        if inherited.is_empty() {
            return;
        }
        let governing = match package.get("workspace").and_then(Value::as_str) {
            Some(path) => {
                let path = dir.join(path);
                self.inside(&path)
                    .then(|| physical(&self.root, &path))
                    .flatten()
                    .filter(|root| members.contains_key(root))
            }
            None => self.nearest_workspace(dir, members),
        };
        let member = governing
            .as_ref()
            .is_some_and(|root| members[root].contains(dir));
        if member {
            return;
        }
        let detail = match governing {
            Some(root) => format!(
                "inherits from the workspace in {}, which does not have this package as a member",
                root.strip_prefix(&self.root).unwrap_or(&root).join(MANIFEST).display()
            ),
            None => "inherits from a workspace, but no workspace root inside the plugin directory governs this package".to_string(),
        };
        for key in inherited {
            self.problem(dir, key, detail.clone());
        }
    }

    /// The nearest workspace root from `dir` upward, up to the plugin
    /// directory, that does not exclude `dir`.
    fn nearest_workspace(
        &self,
        dir: &Path,
        members: &BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    ) -> Option<PathBuf> {
        let mut current = Some(dir);
        while let Some(candidate) = current.filter(|c| c.starts_with(&self.root)) {
            if let Some(found) = members.get(candidate) {
                let workspace = self.manifests[candidate].get("workspace");
                let excluded = strings(workspace.and_then(|w| w.get("exclude")))
                    .into_iter()
                    .flatten()
                    .filter_map(|path| lexical(&candidate.join(path)))
                    .any(|path| dir.starts_with(path));
                if !excluded || found.contains(dir) {
                    return Some(candidate.to_path_buf());
                }
            }
            current = candidate.parent();
        }
        None
    }
}

/// Each dependency entry that is a table, with its key and name: the
/// dependency tables of the manifest and of each `[target.<cfg>]`.
fn dependency_entries(manifest: &Table) -> Vec<(String, &str, &Table)> {
    let mut tables: Vec<(String, &Table)> = Vec::new();
    for name in DEPENDENCY_TABLES {
        if let Some(table) = manifest.get(*name).and_then(Value::as_table) {
            tables.push(((*name).to_string(), table));
        }
    }
    if let Some(targets) = manifest.get("target").and_then(Value::as_table) {
        for (cfg, target) in targets {
            for name in DEPENDENCY_TABLES {
                if let Some(table) = target.get(*name).and_then(Value::as_table) {
                    tables.push((format!("target.{}.{name}", quoted(cfg)), table));
                }
            }
        }
    }
    tables
        .into_iter()
        .flat_map(|(prefix, table)| {
            table.iter().filter_map(move |(name, entry)| {
                let key = format!("{prefix}.{}", quoted(name));
                Some((key, name.as_str(), entry.as_table()?))
            })
        })
        .collect()
}

/// The keys of the manifest that inherit from the workspace
/// (`package.version.workspace`, `dependencies.foo.workspace`).
fn inherited_keys(manifest: &Table) -> Vec<String> {
    let is_inherited =
        |value: &Value| value.get("workspace").and_then(Value::as_bool) == Some(true);
    let mut keys = Vec::new();
    if let Some(package) = manifest.get("package").and_then(Value::as_table) {
        for (field, value) in package {
            if is_inherited(value) {
                keys.push(format!("package.{}.workspace", quoted(field)));
            }
        }
    }
    for (key, _, entry) in dependency_entries(manifest) {
        if entry.get("workspace").and_then(Value::as_bool) == Some(true) {
            keys.push(format!("{key}.workspace"));
        }
    }
    if manifest.get("lints").is_some_and(is_inherited) {
        keys.push("lints.workspace".to_string());
    }
    keys
}

/// The items of a string array; `None` for an item that is not a string.
fn strings(value: Option<&Value>) -> Vec<Option<String>> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}

/// A key as TOML writes it: bare when it can be.
fn quoted(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        key.to_string()
    } else {
        format!("{key:?}")
    }
}

/// `path` (absolute) with `.` and `..` taken as written, without the file
/// system; `None` when `..` climbs above `/`.
fn lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    Some(out)
}

/// `path` (absolute) as the file system resolves it: each link followed,
/// `..` taken after the links before it; the part that does not exist is
/// taken lexically. Only paths in `root` (canonical) are looked up: an
/// ancestor of `root` is taken as it is, and a path outside it that
/// would be looked up (through a link, say) gives `None`, as a loop of
/// links does.
fn physical(root: &Path, path: &Path) -> Option<PathBuf> {
    resolve(root, PathBuf::from("/"), path)
}

/// `rest` as [`physical`] resolves it from `start`, a path that it
/// resolved already (no link in it): only the components of `rest` are
/// looked up, so that a walk down one component at a time looks each up
/// once.
fn resolve(root: &Path, start: PathBuf, rest: &Path) -> Option<PathBuf> {
    looked_up("resolve", &start.join(rest));
    let mut pending: VecDeque<OsString> = VecDeque::new();
    let mut current = start;
    for component in rest.components() {
        match component {
            Component::Normal(name) => pending.push_back(name.to_os_string()),
            Component::ParentDir => pending.push_back("..".into()),
            Component::RootDir => current = PathBuf::from("/"),
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            current.pop();
            continue;
        }
        if name == "." {
            continue;
        }
        let next = current.join(&name);
        if !next.starts_with(root) {
            if root.starts_with(&next) {
                current = next;
                continue;
            }
            return None;
        }
        match lstat(&next) {
            Ok(metadata) if metadata.is_symlink() => {
                links += 1;
                if links > 40 {
                    return None;
                }
                let target = readlink(&next).ok()?;
                if target.is_absolute() {
                    current = PathBuf::from("/");
                }
                for component in target.components().rev() {
                    match component {
                        Component::Normal(name) => pending.push_front(name.to_os_string()),
                        Component::ParentDir => pending.push_front("..".into()),
                        Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
                    }
                }
            }
            _ => current = next,
        }
    }
    Some(current)
}

fn is_glob(component: &str) -> bool {
    component.contains(['*', '?', '['])
}

/// The components of `pattern` before its first glob component, joined,
/// and the components from it on.
fn split_glob(pattern: &str) -> (PathBuf, Vec<String>) {
    let mut literal = if pattern.starts_with('/') {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    let mut rest = Vec::new();
    for component in pattern.split('/') {
        if rest.is_empty() && !is_glob(component) {
            literal.push(component);
        } else {
            rest.push(component.to_string());
        }
    }
    (literal, rest)
}

/// The directories `pattern` (relative to `base`, glob syntax as Cargo's
/// `glob` crate reads it) matches, each as it resolves inside `root`, the
/// plugin directory; the caller has checked the pattern
/// ([`Check::admissible`]). After each component every path is resolved
/// from its resolved parent, so that each component is looked up once,
/// and kept once, so a directory reached twice (through a link, say) is
/// walked once, and a `**` walks each directory once. A path that resolves
/// outside `root` stops the expansion before anything below it is read:
/// `Err` holds it as the pattern spelled it.
fn expand(root: &Path, base: &Path, pattern: &str) -> Result<Vec<PathBuf>, PathBuf> {
    let start = physical(root, base)
        .filter(|p| p.starts_with(root))
        .ok_or_else(|| base.to_path_buf())?;
    let mut current = vec![start];
    for component in pattern.split('/') {
        // Each path the component reaches, as its resolved parent and its
        // name: only the name is resolved.
        let steps: Vec<(PathBuf, OsString)> = match component {
            "" | "." => continue,
            "**" => {
                let mut seen = BTreeSet::new();
                let mut all = Vec::new();
                for dir in &current {
                    descendants(dir, &mut seen, &mut all);
                }
                all.into_iter()
                    .filter_map(|path| {
                        Some((
                            path.parent()?.to_path_buf(),
                            path.file_name()?.to_os_string(),
                        ))
                    })
                    .collect()
            }
            glob if is_glob(glob) => current
                .iter()
                .flat_map(|dir| {
                    entries(dir)
                        .filter(|entry| {
                            entry
                                .file_name()
                                .to_str()
                                .is_some_and(|name| glob_match(glob.as_bytes(), name.as_bytes()))
                        })
                        .map(|entry| (dir.clone(), entry.file_name()))
                })
                .collect(),
            literal => current
                .iter()
                .map(|dir| (dir.clone(), OsString::from(literal)))
                .collect(),
        };
        let mut seen = BTreeSet::new();
        let mut resolved = Vec::new();
        for (parent, name) in steps {
            let found = resolve(root, parent.clone(), Path::new(&name));
            match found.filter(|p| p.starts_with(root)) {
                Some(p) => {
                    if seen.insert(p.clone()) {
                        resolved.push(p);
                    }
                }
                None => return Err(parent.join(name)),
            }
        }
        current = resolved;
    }
    // Resolved: no link is followed.
    current.retain(|path| lstat(path).is_ok_and(|m| m.is_dir()));
    Ok(current)
}

/// `dir` and every directory below it, without following links below it,
/// added to `out` unless `seen` has `dir`: a directory in `seen` was
/// walked already, with everything below it. A link is added, neither
/// walked nor followed: the caller resolves it, inside the plugin
/// directory only, and drops a path added twice.
fn descendants(dir: &Path, seen: &mut BTreeSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if !seen.insert(dir.to_path_buf()) {
        return;
    }
    out.push(dir.to_path_buf());
    for entry in entries(dir) {
        let path = entry.path();
        let Ok(metadata) = lstat(&path) else {
            continue;
        };
        if metadata.is_dir() {
            descendants(&path, seen, out);
        } else if metadata.is_symlink() {
            out.push(path);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Each lookup of the file system on this thread, by what it asked:
    /// `list` (read a directory), `metadata`, `link` (read a link), and
    /// `resolve` (a path given to [`physical`]).
    static LOOKUPS: std::cell::RefCell<Vec<(&'static str, PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Records a lookup of `path` for the tests ([`LOOKUPS`]); nothing
/// otherwise.
fn looked_up(kind: &'static str, path: &Path) {
    #[cfg(test)]
    LOOKUPS.with(|lookups| lookups.borrow_mut().push((kind, path.to_path_buf())));
    #[cfg(not(test))]
    let _ = (kind, path);
}

/// [`fs::symlink_metadata`], recorded.
fn lstat(path: &Path) -> std::io::Result<fs::Metadata> {
    looked_up("metadata", path);
    fs::symlink_metadata(path)
}

/// [`fs::read_link`], recorded.
fn readlink(path: &Path) -> std::io::Result<PathBuf> {
    looked_up("link", path);
    fs::read_link(path)
}

/// The entries of `dir` that a glob reads; none when it cannot be read.
fn entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    looked_up("list", dir);
    fs::read_dir(dir).into_iter().flatten().flatten()
}

/// One element of a glob component.
enum GlobToken<'a> {
    Star,
    Any,
    /// `[...]` (`[!...]` when negated): single bytes and `a-z` ranges.
    Class {
        negated: bool,
        class: &'a [u8],
    },
    Literal(u8),
}

impl GlobToken<'_> {
    /// Whether this token (not `*`) matches the byte `b`.
    fn matches(&self, b: u8) -> bool {
        match self {
            GlobToken::Star | GlobToken::Any => true,
            GlobToken::Literal(literal) => *literal == b,
            GlobToken::Class { negated, class } => {
                let mut found = false;
                let mut i = 0;
                while i < class.len() {
                    if i + 2 < class.len() && class[i + 1] == b'-' {
                        found |= class[i] <= b && b <= class[i + 2];
                        i += 3;
                    } else {
                        found |= class[i] == b;
                        i += 1;
                    }
                }
                found != *negated
            }
        }
    }
}

/// The tokens of the glob component `pattern`. A `[` without a closing
/// `]` is a literal; a `]` right after the opening bracket (and its `!`)
/// is part of the class. Linear in the length of `pattern`: the next `]`
/// from each position is found once, not again for each `[`.
fn glob_tokens(pattern: &[u8]) -> Vec<GlobToken<'_>> {
    // `close[i]`: the position of the first `]` at or after `i`.
    let mut close = vec![None; pattern.len() + 1];
    for i in (0..pattern.len()).rev() {
        close[i] = if pattern[i] == b']' {
            Some(i)
        } else {
            close[i + 1]
        };
    }
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < pattern.len() {
        let first = pattern[i];
        i += 1;
        match first {
            b'*' => tokens.push(GlobToken::Star),
            b'?' => tokens.push(GlobToken::Any),
            b'[' => {
                let (negated, body) = match pattern.get(i) {
                    Some(b'!') => (true, i + 1),
                    _ => (false, i),
                };
                // The class has at least one byte, so a `]` right after
                // the bracket is part of it.
                match close.get(body + 1).copied().flatten() {
                    Some(end) => {
                        tokens.push(GlobToken::Class {
                            negated,
                            class: &pattern[body..end],
                        });
                        i = end + 1;
                    }
                    None => tokens.push(GlobToken::Literal(b'[')),
                }
            }
            literal => tokens.push(GlobToken::Literal(literal)),
        }
    }
    tokens
}

/// Whether `name` matches one glob component: `*`, `?`, `[...]` and
/// `[!...]`. The work is bounded by the product of the lengths of the
/// pattern and the name, however many `*` the pattern has: a vendor's
/// manifest gives the pattern.
fn glob_match(pattern: &[u8], name: &[u8]) -> bool {
    let tokens = glob_tokens(pattern);
    // `next[j]`: whether the tokens after the current one match
    // `name[j..]`; filled from the last token back.
    let mut next = vec![false; name.len() + 1];
    next[name.len()] = true;
    for token in tokens.iter().rev() {
        let mut current = vec![false; name.len() + 1];
        for j in (0..=name.len()).rev() {
            current[j] = match token {
                GlobToken::Star => next[j] || (j < name.len() && current[j + 1]),
                token => j < name.len() && token.matches(name[j]) && next[j + 1],
            };
        }
        next = current;
    }
    next[0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A plugin directory `plugin` inside a test directory, and the test
    /// directory, whose other entries are outside the plugin.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("lunar-cargo-inputs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let plugin = dir.join("plugin");
        fs::create_dir_all(&plugin).unwrap();
        (dir, plugin)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const PACKAGE: &str = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

    /// The (file, key) of each problem.
    fn found(dir: &Path) -> Vec<(String, String)> {
        outside_inputs(dir)
            .unwrap()
            .into_iter()
            .map(|p| (p.file.display().to_string(), p.key))
            .collect()
    }

    fn pair(file: &str, key: &str) -> (String, String) {
        (file.to_string(), key.to_string())
    }

    #[test]
    fn a_path_dependency_outside_is_named() {
        let (dir, plugin) = scratch("dependency");
        write(&dir.join("shared/Cargo.toml"), PACKAGE);
        write(
            &plugin.join("Cargo.toml"),
            &format!(
                "{PACKAGE}\n[dependencies]\nshared = {{ path = \"../shared\" }}\ninner = {{ path = \"inner\" }}\n\n[target.'cfg(unix)'.build-dependencies]\nunix = {{ path = \"inner/../../shared\" }}\n"
            ),
        );
        write(&plugin.join("inner/Cargo.toml"), PACKAGE);
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "dependencies.shared.path"),
                pair(
                    "Cargo.toml",
                    "target.\"cfg(unix)\".build-dependencies.unix.path"
                ),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_path_through_a_link_out_of_the_directory_is_outside() {
        let (dir, plugin) = scratch("link");
        write(&dir.join("shared/Cargo.toml"), PACKAGE);
        symlink(dir.join("shared"), plugin.join("vendored")).unwrap();
        fs::create_dir_all(plugin.join("deep")).unwrap();
        // Lexically `inside` stays inside, on disk it is `dir`.
        symlink(dir.join("shared"), plugin.join("deep/up")).unwrap();
        write(
            &plugin.join("Cargo.toml"),
            &format!(
                "{PACKAGE}\n[dependencies]\nvendored = {{ path = \"vendored\" }}\nup = {{ path = \"deep/up/../shared\" }}\n"
            ),
        );
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "dependencies.up.path"),
                pair("Cargo.toml", "dependencies.vendored.path"),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_shared_dependency_path_outside_is_named_in_the_workspace_root() {
        let (dir, plugin) = scratch("shared");
        write(&dir.join("shared/Cargo.toml"), PACKAGE);
        write(
            &plugin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"probe\"]\n\n[workspace.dependencies]\nshared = { path = \"../shared\" }\n",
        );
        write(
            &plugin.join("probe/Cargo.toml"),
            &format!("{PACKAGE}\n[dependencies]\nshared = {{ workspace = true }}\n"),
        );
        assert_eq!(
            found(&plugin),
            [pair("Cargo.toml", "workspace.dependencies.shared.path")]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replace_and_patch_paths_outside_are_named() {
        let (dir, plugin) = scratch("replace");
        write(
            &plugin.join("Cargo.toml"),
            &format!(
                "{PACKAGE}\n[replace]\n\"serde:1.0.0\" = {{ path = \"../serde\" }}\n\n[patch.crates-io]\nlog = {{ path = \"/opt/log\" }}\n"
            ),
        );
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "patch.crates-io.log.path"),
                pair("Cargo.toml", "replace.\"serde:1.0.0\".path"),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_workspace_outside_is_named() {
        let (dir, plugin) = scratch("workspace");
        write(
            &dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"plugin\"]\n\n[workspace.package]\nversion = \"0.1.0\"\n",
        );
        write(
            &plugin.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nworkspace = \"..\"\nversion = { workspace = true }\n",
        );
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "package.version.workspace"),
                pair("Cargo.toml", "package.workspace"),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_build_script_and_target_sources_outside_are_named() {
        let (dir, plugin) = scratch("targets");
        write(
            &plugin.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nbuild = \"../build.rs\"\n\n[lib]\npath = \"../lib.rs\"\n\n[[bin]]\nname = \"a\"\npath = \"src/a.rs\"\n\n[[bin]]\nname = \"b\"\npath = \"../b.rs\"\n\n[[bench]]\nname = \"c\"\npath = \"/tmp/c.rs\"\n",
        );
        // A default source that is a link out.
        fs::create_dir_all(plugin.join("src")).unwrap();
        write(&dir.join("main.rs"), "fn main() {}\n");
        symlink(dir.join("main.rs"), plugin.join("src/main.rs")).unwrap();
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "bench[0].path"),
                pair("Cargo.toml", "bin.path"),
                pair("Cargo.toml", "bin[1].path"),
                pair("Cargo.toml", "lib.path"),
                pair("Cargo.toml", "package.build"),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inheriting_from_a_workspace_that_is_not_the_one_inside_is_named() {
        let (dir, plugin) = scratch("inherit");
        // No workspace inside: the one above the plugin directory does not
        // count.
        write(
            &dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"plugin\"]\n\n[workspace.package]\nversion = \"0.1.0\"\n",
        );
        write(
            &plugin.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion.workspace = true\n\n[lints]\nworkspace = true\n",
        );
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "lints.workspace"),
                pair("Cargo.toml", "package.version.workspace"),
            ]
        );
        // A workspace inside that does not have the package as a member.
        write(
            &plugin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n\n[workspace.package]\nversion = \"0.1.0\"\n",
        );
        write(&plugin.join("a/Cargo.toml"), PACKAGE);
        write(
            &plugin.join("b/Cargo.toml"),
            "[package]\nname = \"b\"\nversion.workspace = true\n",
        );
        assert_eq!(
            found(&plugin),
            [pair("b/Cargo.toml", "package.version.workspace")]
        );
        // Excluded from that workspace, with no other one up to the plugin
        // directory.
        write(
            &plugin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"*\"]\nexclude = [\"b\"]\n\n[workspace.package]\nversion = \"0.1.0\"\n",
        );
        assert_eq!(
            found(&plugin),
            [pair("b/Cargo.toml", "package.version.workspace")]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn workspace_members_outside_are_named() {
        let (dir, plugin) = scratch("members");
        fs::create_dir_all(dir.join("other")).unwrap();
        fs::create_dir_all(plugin.join("crates")).unwrap();
        symlink(dir.join("other"), plugin.join("crates/linked")).unwrap();
        write(
            &plugin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"../*\", \"crates/*\", \"crates/*/../../..\", \"/*\"]\nexclude = [\"../other\"]\n",
        );
        assert_eq!(
            found(&plugin),
            [
                pair("Cargo.toml", "workspace.exclude[0]"),
                pair("Cargo.toml", "workspace.members[0]"),
                pair("Cargo.toml", "workspace.members[1]"),
                pair("Cargo.toml", "workspace.members[2]"),
                pair("Cargo.toml", "workspace.members[3]"),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn top_level_target_and_git_entries_are_named() {
        let (dir, plugin) = scratch("entries");
        write(&plugin.join("Cargo.toml"), PACKAGE);
        fs::create_dir_all(plugin.join("target/debug")).unwrap();
        write(&plugin.join(".git"), "gitdir: /elsewhere\n");
        // Only at the top.
        fs::create_dir_all(plugin.join("src/target")).unwrap();
        assert_eq!(found(&plugin), [pair(".git", ""), pair("target", "")]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_member_by_path_dependency_inherits_from_the_workspace_inside() {
        let (dir, plugin) = scratch("positive");
        write(
            &plugin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"probe\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace.dependencies]\nhelper = { path = \"crates/helper\" }\n",
        );
        write(
            &plugin.join("probe/Cargo.toml"),
            "[package]\nname = \"probe\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nhelper = { workspace = true }\nutil = { path = \"../crates/util\" }\n",
        );
        // Not in `members`: members through path dependencies.
        write(
            &plugin.join("crates/helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion.workspace = true\n\n[lints]\nworkspace = true\n",
        );
        write(
            &plugin.join("crates/util/Cargo.toml"),
            "[package]\nname = \"util\"\nversion.workspace = true\n\n[dependencies]\nhelper.workspace = true\n",
        );
        write(&plugin.join("probe/src/main.rs"), "fn main() {}\n");
        assert_eq!(found(&plugin), Vec::<(String, String)>::new());
        // The same through a link that stays inside.
        symlink(plugin.join("crates"), plugin.join("probe/crates")).unwrap();
        write(
            &plugin.join("probe/Cargo.toml"),
            "[package]\nname = \"probe\"\nversion.workspace = true\n\n[dependencies]\nutil = { path = \"crates/util\" }\n",
        );
        assert_eq!(found(&plugin), Vec::<(String, String)>::new());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn glob_components_match_as_cargo_does() {
        assert!(glob_match(b"*", b"probe"));
        assert!(glob_match(b"pro*e", b"probe"));
        assert!(glob_match(b"p?obe", b"probe"));
        assert!(glob_match(b"[a-p]robe", b"probe"));
        assert!(!glob_match(b"[!p]robe", b"probe"));
        assert!(!glob_match(b"*x", b"probe"));
        assert!(glob_match(b"a*b*c", b"axxbyyc"));
        assert!(glob_match(b"[ab", b"[ab"));
        assert!(glob_match(b"[]x]", b"]"));
        assert!(!glob_match(b"[!]x]", b"x"));
        assert!(!glob_match(b"?", b""));
    }

    #[test]
    fn the_locked_tree_names_a_top_level_target() {
        let listing = [
            "100644 blob 1\tp/rusty/Cargo.toml",
            "100644 blob 2\tp/rusty/target/seen",
            "120000 blob 3\tp/rusty/src/link",
            "100644 blob 4\tp/rusty/src/target",
            "100644 blob 5\tp/rusty-other/target/x",
        ]
        .join("\0");
        let found = locked_entries(listing.as_bytes(), "p/rusty").unwrap();
        let files: Vec<_> = found.problems.iter().map(|p| p.file.clone()).collect();
        assert_eq!(files, [PathBuf::from("target")]);
    }

    #[test]
    fn a_glob_with_many_stars_that_does_not_match_finishes_quickly() {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let pattern = "*a".repeat(16) + "b";
            let name = "a".repeat(64);
            let _ = sent.send(glob_match(pattern.as_bytes(), name.as_bytes()));
        });
        let found = received.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(found, Ok(false));
    }

    #[test]
    fn a_glob_with_many_unclosed_classes_finishes_quickly() {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut found = Vec::new();
            for pattern in [
                "[".repeat(1 << 19),
                "[!".repeat(1 << 18),
                "[a".repeat(1 << 18),
            ] {
                found.push(glob_match(pattern.as_bytes(), b"a"));
            }
            let _ = sent.send(found);
        });
        let found = received.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(found, Ok(vec![false, false, false]));
        // The classes still read as before.
        assert!(glob_match(b"[[]x", b"[x"));
        assert!(glob_match(b"[]]", b"]"));
        assert!(glob_match(b"[!]]", b"a"));
        assert!(glob_match(b"[a-c][", b"b["));
    }

    /// Each lookup that `f` made ([`LOOKUPS`]).
    fn lookups_of(f: impl FnOnce()) -> Vec<(&'static str, PathBuf)> {
        LOOKUPS.with(|lookups| lookups.borrow_mut().clear());
        f();
        LOOKUPS.with(|lookups| lookups.take())
    }

    /// The directories that `f` read for a glob, each as it resolves.
    fn listed_by(f: impl FnOnce()) -> Vec<PathBuf> {
        lookups_of(f)
            .into_iter()
            .filter(|(kind, _)| *kind == "list")
            .map(|(_, dir)| fs::canonicalize(&dir).unwrap_or(dir))
            .collect()
    }

    #[test]
    fn a_member_pattern_out_of_the_plugin_directory_is_never_walked() {
        let (dir, plugin) = scratch("never-walked");
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("a/b")).unwrap();
        symlink(&outside, plugin.join("link")).unwrap();
        write(
            &plugin.join("Cargo.toml"),
            &format!(
                "[workspace]\nmembers = [\"{}/**\", \"*/**\"]\nexclude = [\"{}/*\"]\n",
                outside.display(),
                outside.display()
            ),
        );
        let mut problems = Vec::new();
        let listed = listed_by(|| problems = found(&plugin));
        assert_eq!(
            problems,
            [
                pair("Cargo.toml", "workspace.exclude[0]"),
                pair("Cargo.toml", "workspace.members[0]"),
                pair("Cargo.toml", "workspace.members[1]"),
            ]
        );
        let root = fs::canonicalize(&plugin).unwrap();
        assert!(!listed.is_empty());
        for walked in &listed {
            assert!(walked.starts_with(&root), "{} was walked", walked.display());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_rejected_exclude_is_never_resolved_and_nothing_outside_is_looked_up() {
        let (dir, plugin) = scratch("rejected-exclude");
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("x")).unwrap();
        fs::create_dir_all(plugin.join("a")).unwrap();
        symlink(&outside, plugin.join("link")).unwrap();
        fs::write(outside.join("file"), "").unwrap();
        symlink(outside.join("file"), plugin.join("a/file")).unwrap();
        write(
            &plugin.join("Cargo.toml"),
            &format!(
                "[workspace]\nmembers = [\"a\", \"*\", \"a/**\"]\nexclude = [\"{}/x\", \"../outside/x\", \"link/x\"]\n",
                outside.display()
            ),
        );
        let mut problems = Vec::new();
        let lookups = lookups_of(|| problems = found(&plugin));
        assert_eq!(
            problems,
            [
                pair("Cargo.toml", "workspace.exclude[0]"),
                pair("Cargo.toml", "workspace.exclude[1]"),
                pair("Cargo.toml", "workspace.exclude[2]"),
                pair("Cargo.toml", "workspace.members[1]"),
                pair("Cargo.toml", "workspace.members[2]"),
            ]
        );
        let root = fs::canonicalize(&plugin).unwrap();
        // A rejected pattern is never resolved.
        for (kind, path) in &lookups {
            if *kind == "resolve" {
                let spelled = lexical(path).unwrap_or_default();
                assert!(spelled.starts_with(&root), "{} resolved", path.display());
            }
        }
        // Nothing outside the plugin directory is looked up, not even
        // through the link.
        for (kind, path) in &lookups {
            if *kind != "resolve" {
                assert!(path.starts_with(&root), "{kind} of {}", path.display());
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_long_literal_member_takes_lookups_linear_in_its_length() {
        let (dir, plugin) = scratch("long-member");
        let n = 100;
        let path = |prefix: &str| {
            (0..n)
                .map(|i| format!("{prefix}{i}"))
                .collect::<Vec<_>>()
                .join("/")
        };
        let deep = path("d");
        let missing = path("m");
        fs::create_dir_all(plugin.join(&deep)).unwrap();
        write(
            &plugin.join("Cargo.toml"),
            &format!("[workspace]\nmembers = [\"{deep}\", \"{missing}\"]\n"),
        );
        let mut problems = Vec::new();
        let lookups = lookups_of(|| problems = found(&plugin));
        assert_eq!(problems, []);
        let metadata = lookups
            .iter()
            .filter(|(kind, _)| *kind == "metadata")
            .count();
        // Each component is looked up a fixed number of times (finding the
        // manifests, checking each member, expanding it), never once per
        // component before it.
        let bound = 8 * 2 * n;
        assert!(metadata <= bound, "{metadata} lookups, more than {bound}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pattern_longer_than_a_path_is_refused_before_any_lookup() {
        let (dir, plugin) = scratch("long-pattern");
        // PATH_MAX bytes, in 2048 components: one more byte is too long.
        let longest = format!("{}qq", "q/".repeat(2047));
        let too_long = format!("{longest}q");
        assert_eq!(longest.len(), 4096);
        let root = fs::canonicalize(&plugin).unwrap();
        let under = root.join("q");
        let manifest = plugin.join("Cargo.toml");
        for (pattern, refused) in [(&too_long, true), (&longest, false)] {
            write(
                &manifest,
                &format!("[workspace]\nmembers = [\"{pattern}\"]\nexclude = [\"{pattern}\"]\n"),
            );
            let mut problems = Vec::new();
            let lookups = lookups_of(|| problems = outside_inputs(&plugin).unwrap());
            let looked = lookups.iter().any(|(_, path)| path.starts_with(&under));
            if refused {
                let found: Vec<_> = problems
                    .iter()
                    .map(|p| (p.key.as_str(), p.detail.as_str()))
                    .collect();
                assert_eq!(
                    found,
                    [
                        ("workspace.exclude[0]", "is longer than 4096 bytes"),
                        ("workspace.members[0]", "is longer than 4096 bytes"),
                    ]
                );
                assert!(!looked, "{too_long} was looked up");
            } else {
                assert_eq!(problems, []);
                assert!(looked, "{longest} was not looked up");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_reached_twice_through_a_link_is_walked_once() {
        let (dir, plugin) = scratch("walked-once");
        fs::create_dir_all(plugin.join("a/b")).unwrap();
        symlink("a", plugin.join("l")).unwrap();
        let root = fs::canonicalize(&plugin).unwrap();
        let mut matched = Vec::new();
        let listed = listed_by(|| matched = expand(&root, &plugin, "*/**").unwrap());
        let once: BTreeSet<&PathBuf> = listed.iter().collect();
        assert_eq!(once.len(), listed.len(), "{listed:?}");
        assert_eq!(matched, [root.join("a"), root.join("a/b")]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_recursive_components_visit_each_directory_once() {
        let (dir, plugin) = scratch("recursive");
        let plugin = fs::canonicalize(plugin).unwrap();
        let mut deep = plugin.clone();
        for i in 0..20 {
            deep.push(format!("d{i}"));
        }
        fs::create_dir_all(deep.join("x")).unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let base = plugin.clone();
        std::thread::spawn(move || {
            let pattern = "**/".repeat(10) + "x";
            let _ = sent.send(expand(&base, &base, &pattern));
        });
        let found = received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expanding repeated ** took too long");
        assert_eq!(found, Ok(vec![deep.join("x")]));
        fs::remove_dir_all(&dir).unwrap();
    }
}
