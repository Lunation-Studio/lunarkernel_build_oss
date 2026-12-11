// SPDX-License-Identifier: Apache-2.0
//! The input of a `scan` hook: copies of feature directories below `in/`
//! of the run's private parent, which the sandbox shows read-only at
//! [`lunar_plugin_api::scan::SCAN_INPUT_DIR`].
//!
//! lunar copies, it never binds a source tree: the vendor root is opened
//! once (links allowed, it is the user's choice), every directory below it
//! is opened `O_NOFOLLOW` under the descriptor of its parent, and every
//! file is looked at through an `O_PATH|O_NOFOLLOW` descriptor before the
//! same inode is reopened for reading ([`tree::input_entry`],
//! [`tree::reopen_input`]). Links, names that are not UTF-8 or hold a
//! control character, and, among the files to copy, special files, files
//! with more than one link and files over [`FILE_LIMIT`] are
//! [`Entry::Rejected`] and never read. Only `.rs`, `.c` and `.h` files are
//! copied; every other file is listed by name and never opened, a regular
//! file with more links and a special file included, so that the plugin
//! sees every name the checks see. The definition files that lunar reads
//! for the scan context ([`DEFINITIONS`]) are read under the same rules as
//! the copied files, a link or another kind of file rejected, but not
//! copied: lunar does not open them again.
//!
//! A unit nested in another unit of the same scan is copied once, with the
//! outer one; its `dir` points into the outer copy.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::tree::{self, InputEntry};
use crate::infra::error::ConfigError;

/// The most bytes lunar copies of one file.
pub const FILE_LIMIT: u64 = 16 << 20;
/// The most bytes lunar copies, and holds of the definition files
/// ([`DEFINITIONS`]), for one scan.
pub const TOTAL_LIMIT: u64 = 256 << 20;
/// The extensions of the files whose contents lunar copies.
pub const COPIED: [&str; 3] = ["rs", "c", "h"];
/// The directory of the copies below the input directory.
pub const SOURCES: &str = "src";
/// The files of a unit, relative to its directory, that lunar reads while
/// it copies the unit and keeps for the scan context: its build
/// description and its kernel types golden.
pub const DEFINITIONS: [&str; 2] = [
    crate::build::index::BUILD_FILE,
    crate::kmi::kernel_types::FILE,
];

/// What the input holds at one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A copied file, with the sha256 of its bytes.
    File {
        sha256: String,
    },
    /// A regular file that lunar lists but does not copy.
    Listed,
    Dir,
    /// A directory that could not be listed: the error.
    Unlistable(String),
    /// A file to copy that could not be read: the error.
    Unreadable(String),
    /// What lunar does not read, and why.
    Rejected(String),
}

impl Entry {
    fn digest_part(&self) -> (&'static str, &str) {
        match self {
            Entry::File { sha256 } => ("file", sha256),
            Entry::Listed => ("listed", ""),
            Entry::Dir => ("dir", ""),
            Entry::Unlistable(why) => ("unlistable", why),
            Entry::Unreadable(why) => ("unreadable", why),
            Entry::Rejected(why) => ("rejected", why),
        }
    }
}

/// One unit of the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitInput {
    /// The feature ID.
    pub id: String,
    /// The feature directory as lunar was given it: `<root>/<id>`.
    pub host: PathBuf,
    /// Its copy, relative to the input directory: `src/<id>`, or a
    /// directory of the copy of the unit it is nested in.
    pub dir: String,
    /// Every regular file, relative to the feature directory, in path
    /// order, copied or not.
    pub files: Vec<String>,
    /// The files of `files` to copy that could not be read.
    pub unread: Vec<String>,
    /// Why each file of `unread` could not be read: the I/O error.
    pub errors: BTreeMap<String, String>,
    /// The copied files whose bytes are not UTF-8, with the error that
    /// reading them as text gives. They are copied all the same (a check
    /// may read them lossily); lunar reports them where a check reads text.
    pub not_utf8: BTreeMap<String, String>,
    /// What lunar did not read, relative to the feature directory (empty
    /// for the directory itself), and why.
    pub rejected: Vec<(String, String)>,
    /// The directories that could not be listed, relative to the feature
    /// directory (empty for the directory itself), and the error.
    pub unlistable: Vec<(String, String)>,
    /// The bytes of each file of [`DEFINITIONS`] that the unit has.
    pub definitions: BTreeMap<String, Vec<u8>>,
}

impl UnitInput {
    /// Whether the unit goes to the plugin: nothing in it was rejected.
    pub fn handed(&self) -> bool {
        self.rejected.is_empty()
    }
}

/// The copied input of one scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanInput {
    /// The units in the order they were asked for.
    pub units: Vec<UnitInput>,
    /// Every path below the input directory, relative to it.
    pub manifest: BTreeMap<String, Entry>,
    /// The sha256 of the manifest ([`digest`]).
    pub digest: String,
    /// The bytes copied.
    pub bytes: u64,
}

/// The sha256 of `manifest`: of each path, in order, with its kind and its
/// sha256 or error, each part length-prefixed.
pub fn digest(manifest: &BTreeMap<String, Entry>) -> String {
    let mut hash = Sha256::new();
    for (path, entry) in manifest {
        let (kind, value) = entry.digest_part();
        for part in [path.as_bytes(), kind.as_bytes(), value.as_bytes()] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
    }
    crate::source::content::hex(&hash.finalize())
}

/// Whether lunar copies the contents of the file `name`.
fn copied(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| COPIED.contains(&ext))
}

/// Copies the feature directories `ids` of the vendor tree at `root` into
/// the new directory `dest` (mode 0700), below [`SOURCES`]. `protected`
/// lists directories relative to `root` that no unit may hold, be or lie
/// in (the vendor roots' `allow/`): such a unit is `config.invalid`, and
/// nothing is created. More than [`TOTAL_LIMIT`] bytes, copied and held
/// together, is an error.
pub fn copy(root: &Path, ids: &[String], protected: &[String], dest: &Path) -> Result<ScanInput> {
    copy_from(&|_: &str| root, ids, protected, dest)
}

/// [`copy`] of units that come from several vendor trees: `tree_of`
/// gives the tree each unit is read from (the staged directory of its
/// repository), and every unit lands in the one input below `dest`. A
/// unit nested in a unit of another tree is an error: it would be read
/// from the outer unit's tree.
pub fn copy_from<'t>(
    tree_of: &dyn Fn(&str) -> &'t Path,
    ids: &[String],
    protected: &[String],
    dest: &Path,
) -> Result<ScanInput> {
    copy_within(tree_of, ids, protected, dest, TOTAL_LIMIT)
}

/// [`copy_from`] with at most `limit` bytes copied and held.
fn copy_within<'t>(
    tree_of: &dyn Fn(&str) -> &'t Path,
    ids: &[String],
    protected: &[String],
    dest: &Path,
    limit: u64,
) -> Result<ScanInput> {
    let mut ids: Vec<&String> = ids.iter().collect();
    ids.sort();
    ids.dedup();
    // A feature ID names a directory below `root`, one plain part per
    // directory: never `.`, `..`, an absolute path or an empty part.
    if let Some(id) = ids.iter().find(|id| {
        id.split('/')
            .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
    }) {
        bail!(
            "{} is not a feature ID; lunar copies only directories below the vendor tree",
            crate::infra::report::display_text(id)
        );
    }
    for id in &ids {
        if let Some(dir) = protected
            .iter()
            .find(|dir| dir.starts_with(&format!("{id}/")))
        {
            return Err(ConfigError::new(format!(
                "feature {id} holds {dir}/, the exemption entries of a vendor; lunar never hands them to a plugin"
            ))
            .into());
        }
        if let Some(dir) = protected
            .iter()
            .find(|dir| id.as_str() == dir.as_str() || id.starts_with(&format!("{dir}/")))
        {
            return Err(ConfigError::new(format!(
                "feature {id} is in {dir}/, the exemption entries of a vendor; lunar never hands them to a plugin"
            ))
            .into());
        }
    }
    if let Some((id, outer)) = ids.iter().find_map(|id| {
        ids.iter()
            .find(|outer| id.starts_with(&format!("{outer}/")) && tree_of(id) != tree_of(outer))
            .map(|outer| (id, outer))
    }) {
        return Err(ConfigError::new(format!(
            "feature {id} lies in feature {outer} of another repository with features; lunar copies a feature only from its own repository"
        ))
        .into());
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dest)
        .with_context(|| format!("cannot create {}", dest.display()))?;
    let dest_dir =
        tree::open_dir(dest).with_context(|| format!("cannot open {}", dest.display()))?;
    // Each vendor tree is opened once, following a link only at its top.
    let mut trees: BTreeMap<&'t Path, File> = BTreeMap::new();
    for id in &ids {
        let root = tree_of(id);
        if !trees.contains_key(root) {
            let dir = tree::open_dir_following_links(root)
                .with_context(|| format!("cannot open the vendor tree {}", root.display()))?;
            trees.insert(root, dir);
        }
    }
    tree::make_dir_at(&dest_dir, OsStr::new(SOURCES), 0o700)?;
    let sources = tree::open_child(&dest_dir, OsStr::new(SOURCES), true)?;
    let mut copy = Copy {
        manifest: BTreeMap::new(),
        bytes: 0,
        held: 0,
        limit,
    };
    // The walks of the outermost units, each with its files in path order.
    let mut walks: BTreeMap<&str, Walk> = BTreeMap::new();
    for id in &ids {
        if ids.iter().any(|outer| id.starts_with(&format!("{outer}/"))) {
            continue;
        }
        let wanted = definitions_of(id, &ids);
        let walk = copy.unit(&trees[tree_of(id)], &sources, id, &wanted)?;
        walks.insert(id.as_str(), walk);
    }
    let mut units = Vec::new();
    for id in &ids {
        let (outer, walk) = walks
            .iter_mut()
            .find(|(outer, _)| id.as_str() == **outer || id.starts_with(&format!("{outer}/")))
            .expect("every unit is in an outermost unit");
        let sub = id[outer.len()..].trim_start_matches('/');
        units.push(walk.unit_input(id, sub, tree_of(id)));
    }
    let digest = digest(&copy.manifest);
    Ok(ScanInput {
        units,
        manifest: copy.manifest,
        digest,
        bytes: copy.bytes,
    })
}

/// The paths of the [`DEFINITIONS`] of the outermost unit `outer` and of
/// the units of `ids` nested in it, relative to its directory.
fn definitions_of(outer: &str, ids: &[&String]) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for id in ids {
        let sub = if id.as_str() == outer {
            ""
        } else if let Some(sub) = id.strip_prefix(&format!("{outer}/")) {
            sub
        } else {
            continue;
        };
        for file in DEFINITIONS {
            paths.insert(if sub.is_empty() {
                file.to_string()
            } else {
                format!("{sub}/{file}")
            });
        }
    }
    paths
}

/// What one walk found, relative to the outermost unit's directory, in
/// path order.
#[derive(Default)]
struct Walk {
    files: Vec<String>,
    unread: Vec<String>,
    errors: Vec<(String, String)>,
    not_utf8: Vec<(String, String)>,
    rejected: Vec<(String, String)>,
    unlistable: Vec<(String, String)>,
    definitions: Vec<(String, Vec<u8>)>,
}

impl Walk {
    /// The input of the unit `id`, the directory `sub` of this walk's unit
    /// (empty for the unit itself). The bytes of its definition files move
    /// to it: each is the definition of one unit only.
    fn unit_input(&mut self, id: &str, sub: &str, root: &Path) -> UnitInput {
        let outer = id[..id.len() - sub.len()].trim_end_matches('/');
        let inside = |path: &str| -> Option<String> {
            if sub.is_empty() {
                return Some(path.to_string());
            }
            if path == sub {
                return Some(String::new());
            }
            path.strip_prefix(sub)?
                .strip_prefix('/')
                .map(str::to_string)
        };
        // What the walk rejected, could not list or could not look at:
        // a path above a nested unit stands for the unit's own directory.
        let above = |path: &str| {
            !sub.is_empty() && (path.is_empty() || sub.starts_with(&format!("{path}/")))
        };
        let pairs = |list: &[(String, String)]| -> Vec<(String, String)> {
            list.iter()
                .filter_map(|(path, why)| {
                    let path = if above(path) {
                        String::new()
                    } else {
                        inside(path)?
                    };
                    Some((path, why.clone()))
                })
                .collect()
        };
        let dir = if sub.is_empty() {
            format!("{SOURCES}/{id}")
        } else {
            format!("{SOURCES}/{outer}/{sub}")
        };
        UnitInput {
            id: id.to_string(),
            host: root.join(id),
            dir,
            files: self.files.iter().filter_map(|p| inside(p)).collect(),
            unread: self.unread.iter().filter_map(|p| inside(p)).collect(),
            errors: pairs(&self.errors).into_iter().collect(),
            not_utf8: pairs(&self.not_utf8).into_iter().collect(),
            rejected: pairs(&self.rejected),
            unlistable: pairs(&self.unlistable),
            definitions: self
                .definitions
                .iter_mut()
                .filter_map(|(path, bytes)| Some((inside(path)?, bytes)))
                .filter(|(path, _)| DEFINITIONS.contains(&path.as_str()))
                .map(|(path, bytes)| (path, std::mem::take(bytes)))
                .collect(),
        }
    }
}

struct Copy {
    manifest: BTreeMap<String, Entry>,
    /// The bytes copied.
    bytes: u64,
    /// The bytes of the definition files read.
    held: u64,
    /// The most bytes copied and held together.
    limit: u64,
}

impl Copy {
    /// Copies the feature directory `id` below `root` into `sources`,
    /// reading the definition files `wanted` (relative to it).
    fn unit(
        &mut self,
        root: &File,
        sources: &File,
        id: &str,
        wanted: &BTreeSet<String>,
    ) -> Result<Walk> {
        let mut walk = Walk::default();
        let base = format!("{SOURCES}/{id}");
        // Down to the feature directory, one part at a time, without
        // following a link.
        let mut src = root.try_clone()?;
        let mut dst = sources.try_clone()?;
        let parts: Vec<&str> = id.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            let name = OsStr::new(part);
            src = match tree::open_child(&src, name, true) {
                Ok(dir) => dir,
                Err(err) if tree::in_the_way(&err) => {
                    let why = "a symbolic link or not a directory".to_string();
                    self.manifest
                        .insert(base.clone(), Entry::Rejected(why.clone()));
                    walk.rejected.push((String::new(), why));
                    return Ok(walk);
                }
                Err(err) => {
                    self.manifest
                        .insert(base.clone(), Entry::Unlistable(err.to_string()));
                    walk.unlistable.push((String::new(), err.to_string()));
                    return Ok(walk);
                }
            };
            match tree::make_dir_at(&dst, name, 0o700) {
                Ok(()) => {}
                Err(err)
                    if err.kind() == std::io::ErrorKind::AlreadyExists && i + 1 < parts.len() => {}
                Err(err) => return Err(err).with_context(|| format!("cannot create {base}")),
            }
            dst = tree::open_child(&dst, name, true)?;
        }
        self.manifest.insert(base.clone(), Entry::Dir);
        self.dir(&src, &dst, &base, "", wanted, &mut walk)?;
        Ok(walk)
    }

    /// Copies the directory `src` (at `rel` below the unit, at `base` below
    /// the input) into `dst`, reading the definition files `wanted`.
    fn dir(
        &mut self,
        src: &File,
        dst: &File,
        base: &str,
        rel: &str,
        wanted: &BTreeSet<String>,
        walk: &mut Walk,
    ) -> Result<()> {
        let join = |a: &str, b: &str| {
            if a.is_empty() {
                b.to_string()
            } else {
                format!("{a}/{b}")
            }
        };
        let names = match list(src) {
            Ok(names) => names,
            Err(err) => {
                let at = join(base, rel).trim_end_matches('/').to_string();
                self.manifest.insert(at, Entry::Unlistable(err.to_string()));
                walk.unlistable.push((rel.to_string(), err.to_string()));
                return Ok(());
            }
        };
        for name in names {
            // A name the plugin could not echo back in a finding, nor lunar
            // print as it is, is never read.
            let odd = match name.to_str() {
                None => Some((name.to_string_lossy(), "a name that is not UTF-8")),
                Some(text) if text.chars().any(char::is_control) => Some((
                    crate::infra::report::display_text(text).into(),
                    "a name with a control character",
                )),
                Some(_) => None,
            };
            if let Some((shown, why)) = odd {
                let shown = join(rel, &shown);
                self.manifest
                    .insert(join(base, &shown), Entry::Rejected(why.to_string()));
                walk.rejected.push((shown, why.to_string()));
                continue;
            }
            let text = name.to_str().expect("checked above");
            let path = join(rel, text);
            let at = join(base, &path);
            let entry = match tree::input_entry(src, &name) {
                Ok(entry) => entry,
                Err(err) => {
                    // Not even looked at: a file that cannot be listed is
                    // unreadable, whatever it is.
                    self.manifest.insert(at, Entry::Unreadable(err.to_string()));
                    walk.files.push(path.clone());
                    walk.errors.push((path.clone(), err.to_string()));
                    walk.unread.push(path);
                    continue;
                }
            };
            let definition = wanted.contains(&path);
            match entry {
                // Only the contents of copied files reach the plugin: a
                // file of another kind with more links, or a special file
                // of another kind, is listed by name and never opened. A
                // definition file is read as a copied one is.
                InputEntry::Linked(_) | InputEntry::Special if !copied(text) && !definition => {
                    self.manifest.insert(at, Entry::Listed);
                    walk.files.push(path);
                }
                InputEntry::Special | InputEntry::Linked(_) => {
                    let why = entry.why().unwrap_or_default();
                    self.manifest.insert(at, Entry::Rejected(why.clone()));
                    walk.rejected.push((path, why));
                }
                InputEntry::Rejected(why) => {
                    self.manifest.insert(at, Entry::Rejected(why.clone()));
                    walk.rejected.push((path, why));
                }
                InputEntry::Dir(child) => {
                    tree::make_dir_at(dst, &name, 0o700)
                        .with_context(|| format!("cannot create {at}"))?;
                    let child_dst = tree::open_child(dst, &name, true)?;
                    self.manifest.insert(at, Entry::Dir);
                    self.dir(&child, &child_dst, base, &path, wanted, walk)?;
                }
                // A directory that cannot be opened cannot be listed.
                InputEntry::Unlistable(err) => {
                    self.manifest.insert(at, Entry::Unlistable(err.to_string()));
                    walk.unlistable.push((path, err.to_string()));
                }
                InputEntry::File(_) if copied(text) => {
                    let entry = match self.read(src, &name, true)? {
                        Got::Bytes(bytes) => {
                            let mut out = tree::create_new_at(dst, &name, 0o400)
                                .with_context(|| format!("cannot create {at}"))?;
                            out.write_all(&bytes)
                                .with_context(|| format!("cannot write {at}"))?;
                            // The error a read as text gives, in the words
                            // of the standard library.
                            if let Err(err) = std::io::read_to_string(bytes.as_slice()) {
                                walk.not_utf8.push((path.clone(), err.to_string()));
                            }
                            walk.files.push(path);
                            Entry::File {
                                sha256: crate::source::content::hex(&Sha256::digest(&bytes)),
                            }
                        }
                        Got::Failed(err) => {
                            walk.files.push(path.clone());
                            walk.errors.push((path.clone(), err.clone()));
                            walk.unread.push(path);
                            Entry::Unreadable(err)
                        }
                        Got::Rejected(why) => {
                            walk.rejected.push((path, why.clone()));
                            Entry::Rejected(why)
                        }
                    };
                    self.manifest.insert(at, entry);
                }
                InputEntry::File(_) if definition => {
                    let entry = match self.read(src, &name, false)? {
                        Got::Bytes(bytes) => {
                            walk.definitions.push((path.clone(), bytes));
                            walk.files.push(path);
                            Entry::Listed
                        }
                        // The scan context cannot do without it.
                        Got::Failed(err) => {
                            let why = format!("lunar cannot read it: {err}");
                            walk.rejected.push((path, why.clone()));
                            Entry::Rejected(why)
                        }
                        Got::Rejected(why) => {
                            walk.rejected.push((path, why.clone()));
                            Entry::Rejected(why)
                        }
                    };
                    self.manifest.insert(at, entry);
                }
                InputEntry::File(_) => {
                    self.manifest.insert(at, Entry::Listed);
                    walk.files.push(path);
                }
            }
        }
        Ok(())
    }

    /// Reads the file `name` below the open directory `dir` with
    /// [`tree::open_input`]; its bytes, copied (`copied`) or held as a
    /// definition, count against the limit of the scan.
    fn read(&mut self, dir: &File, name: &OsStr, copied: bool) -> Result<Got> {
        let file = match tree::open_input(dir, name, FILE_LIMIT) {
            Ok(Ok(file)) => file,
            Ok(Err(why)) => return Ok(Got::Rejected(why)),
            Err(err) => return Ok(Got::Failed(err.to_string())),
        };
        let mut bytes = Vec::new();
        if let Err(err) = (&file).take(FILE_LIMIT + 1).read_to_end(&mut bytes) {
            return Ok(Got::Failed(err.to_string()));
        }
        if bytes.len() as u64 > FILE_LIMIT {
            return Ok(Got::Rejected(format!(
                "more than the {FILE_LIMIT} bytes lunar copies of one file"
            )));
        }
        let limit = self.limit;
        if copied {
            self.bytes += bytes.len() as u64;
        } else {
            self.held += bytes.len() as u64;
        }
        if self.bytes > limit {
            bail!(
                "the sources of the scan are more than the {limit} bytes lunar copies for one scan"
            );
        }
        if self.bytes + self.held > limit {
            bail!(
                "the sources and definition files of the scan are more than the {limit} bytes lunar reads for one scan"
            );
        }
        Ok(Got::Bytes(bytes))
    }
}

enum Got {
    Bytes(Vec<u8>),
    Failed(String),
    Rejected(String),
}

/// The names below the open directory `dir`, sorted by their bytes, so
/// that a depth-first walk visits files in path order.
fn list(dir: &File) -> std::io::Result<Vec<OsString>> {
    let mut names: Vec<OsString> = std::fs::read_dir(tree::descriptor_path(dir))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()?;
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/scan-input")
            .join(name);
        if dir.exists() {
            let _ = crate::infra::home::remove_tree(&dir);
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Every byte below `dir`, file by file.
    fn all_bytes(dir: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                out.extend(all_bytes(&entry.path()));
            } else {
                assert!(kind.is_file(), "{:?} is not a regular file", entry.path());
                out.extend(fs::read(entry.path()).unwrap());
            }
        }
        out
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    const SENTINEL: &str = concat!("-----BEGIN PRIVATE ", "KEY----- sentinel 5c0e8d1f");

    #[test]
    fn sources_are_copied_and_other_files_listed_in_path_order() {
        let base = scratch("copied");
        let root = base.join("vendor");
        write(&root, "core/x/build.toml", "[rust]\n");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        write(&root, "core/x/a-b.rs", "fn b() {}\n");
        write(&root, "core/x/a/z.c", "int z;\n");
        write(&root, "core/x/a/z.h", "int z;\n");
        write(&root, "core/x/README.md", "# x\n");
        let dest = base.join("in");
        let input = copy(&root, &["core/x".to_string()], &[], &dest).unwrap();
        let unit = &input.units[0];
        assert_eq!(unit.dir, "src/core/x");
        assert_eq!(
            unit.files,
            [
                "README.md",
                "a/z.c",
                "a/z.h",
                "a-b.rs",
                "build.toml",
                "lib.rs"
            ]
        );
        assert!(unit.handed() && unit.unread.is_empty() && unit.unlistable.is_empty());
        assert_eq!(
            fs::read_to_string(dest.join("src/core/x/a/z.c")).unwrap(),
            "int z;\n"
        );
        assert!(dest.join("src/core/x/lib.rs").is_file());
        // Only sources are copied.
        assert!(!dest.join("src/core/x/README.md").exists());
        assert!(!dest.join("src/core/x/build.toml").exists());
        assert_eq!(input.manifest["src/core/x/README.md"], Entry::Listed);
        assert_eq!(input.manifest["src/core/x/a"], Entry::Dir);
        assert!(matches!(
            &input.manifest["src/core/x/lib.rs"],
            Entry::File { sha256 } if sha256.len() == 64
        ));
        assert_eq!(input.bytes, 10 + 10 + 7 + 7);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // The same tree gives the same digest; one byte more does not.
        let again = copy(&root, &["core/x".to_string()], &[], &base.join("in2")).unwrap();
        assert_eq!(again.digest, input.digest);
        write(&root, "core/x/lib.rs", "fn a() {} \n");
        let changed = copy(&root, &["core/x".to_string()], &[], &base.join("in3")).unwrap();
        assert_ne!(changed.digest, input.digest);
        // A listed file counts by name: renamed, the digest changes.
        fs::rename(root.join("core/x/README.md"), root.join("core/x/NOTES.md")).unwrap();
        let renamed = copy(&root, &["core/x".to_string()], &[], &base.join("in4")).unwrap();
        assert_ne!(renamed.digest, changed.digest);
    }

    #[test]
    fn units_of_two_trees_land_in_one_input() {
        let base = scratch("trees");
        let (lunar, acme) = (base.join("lunar"), base.join("acme"));
        write(&lunar, "core/x/lib.rs", "fn a() {}\n");
        write(&acme, "acme/y/lib.rs", "fn b() {}\n");
        // A file at acme's path in lunar's tree is never read for acme.
        write(&lunar, "acme/y/lib.rs", "fn lunar() {}\n");
        let tree_of = |id: &str| -> &Path {
            if id.starts_with("acme/") {
                &acme
            } else {
                &lunar
            }
        };
        let ids = ["acme/y".to_string(), "core/x".to_string()];
        let dest = base.join("in");
        let input = copy_from(&tree_of, &ids, &[], &dest).unwrap();
        let host = |id: &str| {
            input
                .units
                .iter()
                .find(|u| u.id == id)
                .unwrap()
                .host
                .clone()
        };
        assert_eq!(host("acme/y"), acme.join("acme/y"));
        assert_eq!(host("core/x"), lunar.join("core/x"));
        assert_eq!(
            fs::read_to_string(dest.join("src/acme/y/lib.rs")).unwrap(),
            "fn b() {}\n"
        );
        assert!(dest.join("src/core/x/lib.rs").is_file());
        // A unit inside a unit of another tree would be read from the
        // outer unit's tree: refused, and nothing is created.
        let nested = ["acme".to_string(), "acme/y".to_string()];
        let tree_of = |id: &str| -> &Path { if id == "acme" { &lunar } else { &acme } };
        let err = copy_from(&tree_of, &nested, &[], &base.join("in-nested")).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "feature acme/y lies in feature acme of another repository with features"
            ),
            "{err:#}"
        );
        assert!(!base.join("in-nested").exists());
    }

    #[test]
    fn a_symlink_or_hard_link_to_a_key_is_rejected_and_never_copied() {
        let base = scratch("links");
        let root = base.join("vendor");
        let key = base.join("signing_key.pem");
        fs::write(&key, SENTINEL).unwrap();
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        std::os::unix::fs::symlink(&key, root.join("core/x/key.rs")).unwrap();
        write(&root, "core/y/lib.rs", "fn b() {}\n");
        fs::hard_link(&key, root.join("core/y/key.rs")).unwrap();
        // A link to a directory with the key in it.
        write(&root, "core/z/lib.rs", "fn c() {}\n");
        std::os::unix::fs::symlink(&base, root.join("core/z/up")).unwrap();
        // A feature directory that is itself a link.
        fs::create_dir_all(root.join("core")).unwrap();
        std::os::unix::fs::symlink(&base, root.join("core/w")).unwrap();
        let ids: Vec<String> = ["core/x", "core/y", "core/z", "core/w"]
            .map(str::to_string)
            .to_vec();
        let dest = base.join("in");
        let input = copy(&root, &ids, &[], &dest).unwrap();
        let by_id = |id: &str| input.units.iter().find(|u| u.id == id).unwrap();
        assert_eq!(
            by_id("core/x").rejected,
            [("key.rs".to_string(), "a symbolic link".to_string())]
        );
        assert_eq!(
            by_id("core/y").rejected,
            [("key.rs".to_string(), "a file with 2 links".to_string())]
        );
        assert_eq!(
            by_id("core/z").rejected,
            [("up".to_string(), "a symbolic link".to_string())]
        );
        assert_eq!(
            by_id("core/w").rejected,
            [(
                String::new(),
                "a symbolic link or not a directory".to_string()
            )]
        );
        for id in ["core/x", "core/y", "core/z", "core/w"] {
            assert!(!by_id(id).handed(), "{id}");
            assert!(!by_id(id).files.iter().any(|f| f == "key.rs"), "{id}");
        }
        // The files beside them are still copied, and the key is nowhere.
        assert!(dest.join("src/core/x/lib.rs").is_file());
        let copied = all_bytes(&dest);
        assert!(!copied.is_empty());
        assert!(!contains(&copied, SENTINEL.as_bytes()));
        assert!(!dest.join("src/core/x/key.rs").exists());
        assert!(!dest.join("src/core/y/key.rs").exists());
        assert!(fs::symlink_metadata(dest.join("src/core/z/up")).is_err());
        assert_eq!(
            input.manifest["src/core/y/key.rs"],
            Entry::Rejected("a file with 2 links".to_string())
        );
    }

    #[test]
    fn open_input_reads_only_a_regular_file_with_one_link() {
        let base = scratch("open-input");
        let key = base.join("key");
        fs::write(&key, SENTINEL).unwrap();
        fs::write(base.join("plain.rs"), "fn a() {}\n").unwrap();
        fs::write(base.join("big.rs"), vec![b'x'; 11]).unwrap();
        std::os::unix::fs::symlink(&key, base.join("link.rs")).unwrap();
        fs::hard_link(&key, base.join("hard.rs")).unwrap();
        let fifo = base.join("fifo.rs");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let dir = tree::open_dir(&base).unwrap();
        let mut text = String::new();
        tree::open_input(&dir, OsStr::new("plain.rs"), 10)
            .unwrap()
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "fn a() {}\n");
        for (name, why) in [
            ("link.rs", "a symbolic link"),
            ("hard.rs", "a file with 2 links"),
            ("fifo.rs", "a special file"),
            ("big.rs", "11 bytes, more than the 10 bytes"),
        ] {
            let got = tree::open_input(&dir, OsStr::new(name), 10).unwrap();
            assert!(
                got.as_ref().is_err_and(|got| got.contains(why)),
                "{name}: {got:?}"
            );
        }
        assert!(tree::open_input(&dir, OsStr::new("missing.rs"), 10).is_err());
    }

    #[test]
    fn a_special_file_and_a_name_that_is_not_utf8_are_rejected() {
        let base = scratch("special");
        let root = base.join("vendor");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("core/x/pipe.rs"))
                .status()
                .unwrap()
                .success()
        );
        let odd = OsStr::from_bytes(b"bad\xff.rs");
        fs::write(root.join("core/x").join(odd), "fn b() {}\n").unwrap();
        fs::write(root.join("core/x/line\nfeed.rs"), "fn c() {}\n").unwrap();
        // A file whose contents lunar does not copy is listed by name with
        // more links, and so is a special file of that kind.
        fs::write(root.join("core/x/notes.txt"), "notes\n").unwrap();
        fs::hard_link(
            root.join("core/x/notes.txt"),
            root.join("core/x/notes2.txt"),
        )
        .unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("core/x/pipe"))
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("core/x/notes.fifo.txt"))
                .status()
                .unwrap()
                .success()
        );
        let input = copy(&root, &["core/x".to_string()], &[], &base.join("in")).unwrap();
        let unit = &input.units[0];
        assert_eq!(
            unit.rejected,
            [
                (
                    "bad\u{fffd}.rs".to_string(),
                    "a name that is not UTF-8".to_string()
                ),
                (
                    "line\\u{a}feed.rs".to_string(),
                    "a name with a control character".to_string()
                ),
                ("pipe.rs".to_string(), "a special file".to_string()),
            ]
        );
        assert_eq!(
            unit.files,
            [
                "lib.rs",
                "notes.fifo.txt",
                "notes.txt",
                "notes2.txt",
                "pipe"
            ]
        );
        for name in ["notes.fifo.txt", "notes2.txt", "pipe"] {
            assert_eq!(
                input.manifest.get(&format!("src/core/x/{name}")),
                Some(&Entry::Listed),
                "{name}"
            );
            assert!(!base.join("in/src/core/x").join(name).exists(), "{name}");
        }
    }

    #[test]
    fn the_definition_files_are_read_once_and_a_link_or_fifo_among_them_is_rejected() {
        let base = scratch("definitions");
        let root = base.join("vendor");
        write(&root, "core/x/build.toml", "[rust]\n");
        write(&root, "core/x/abi/kernel-types.txt", "# golden\n");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        write(&root, "core/x/y/build.toml", "# y\n");
        write(&root, "core/x/z/build.toml", "# not a unit\n");
        write(&root, "core/linked/lib.rs", "fn b() {}\n");
        write(&root, "spare.toml", "[rust]\n");
        fs::hard_link(root.join("spare.toml"), root.join("core/linked/build.toml")).unwrap();
        write(&root, "core/piped/lib.rs", "fn c() {}\n");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("core/piped/build.toml"))
                .status()
                .unwrap()
                .success()
        );
        let ids = ["core/x", "core/x/y", "core/linked", "core/piped"].map(str::to_string);
        let input = copy(&root, &ids, &[], &base.join("in")).unwrap();
        let unit = |id: &str| input.units.iter().find(|u| u.id == id).unwrap();
        let definitions = |id: &str| -> Vec<(String, String)> {
            unit(id)
                .definitions
                .iter()
                .map(|(path, bytes)| (path.clone(), String::from_utf8_lossy(bytes).into_owned()))
                .collect()
        };
        assert_eq!(
            definitions("core/x"),
            [
                ("abi/kernel-types.txt".to_string(), "# golden\n".to_string()),
                ("build.toml".to_string(), "[rust]\n".to_string()),
            ]
        );
        assert_eq!(
            definitions("core/x/y"),
            [("build.toml".to_string(), "# y\n".to_string())]
        );
        assert!(unit("core/x").handed() && unit("core/x/y").handed());
        // Read, never copied for the plugin.
        assert_eq!(
            input.manifest.get("src/core/x/build.toml"),
            Some(&Entry::Listed)
        );
        assert!(!base.join("in/src/core/x/build.toml").exists());
        // A link or a special file is never opened: the unit is rejected.
        for id in ["core/linked", "core/piped"] {
            assert!(definitions(id).is_empty(), "{id}");
            let rejected: Vec<&str> = unit(id).rejected.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(rejected, ["build.toml"], "{id}");
        }
    }

    #[test]
    fn the_definition_files_of_all_units_count_against_the_limit_of_the_scan() {
        let base = scratch("definition-limit");
        let root = base.join("vendor");
        const SIZE: usize = 1000;
        let golden = format!("#{}\n", "x".repeat(SIZE - 2));
        for id in ["core/a", "core/b", "core/c"] {
            write(&root, &format!("{id}/abi/kernel-types.txt"), &golden);
            write(&root, &format!("{id}/lib.rs"), "fn a() {}\n");
        }
        let ids = ["core/a", "core/b", "core/c"].map(str::to_string);
        let source = "fn a() {}\n".len() as u64;
        let all = 3 * (SIZE as u64 + source);
        // Each golden is far below the limit of one file; all of them
        // together, with the copied sources, may not pass the limit of
        // the scan.
        let input =
            copy_within(&|_: &str| root.as_path(), &ids, &[], &base.join("in"), all).unwrap();
        assert_eq!(input.bytes, 3 * source);
        // The last golden passes it.
        let short = all - source - 1;
        let err = copy_within(
            &|_: &str| root.as_path(),
            &ids,
            &[],
            &base.join("in-short"),
            short,
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "the sources and definition files of the scan are more than the {short} bytes lunar reads for one scan"
            )
        );
        // A source that passes the limit with the definitions held: the
        // sources alone are below it.
        let held = all - source;
        let err = copy_within(
            &|_: &str| root.as_path(),
            &ids,
            &[],
            &base.join("in-source"),
            held,
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "the sources and definition files of the scan are more than the {held} bytes lunar reads for one scan"
            )
        );
        // Sources alone above the limit.
        write(&root, "core/d/lib.rs", "fn a() {}\n");
        let ids = ["core/d".to_string()];
        let few = source - 1;
        let err = copy_within(
            &|_: &str| root.as_path(),
            &ids,
            &[],
            &base.join("in-few"),
            few,
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "the sources of the scan are more than the {few} bytes lunar copies for one scan"
            )
        );
    }

    #[test]
    fn a_nested_feature_is_copied_once_inside_its_parent() {
        let base = scratch("nested");
        let root = base.join("vendor");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        write(&root, "core/x/y/lib.rs", "fn b() {}\n");
        write(&root, "core/x/y/build.toml", "");
        write(&root, "core/x/y/z/deep.rs", "fn c() {}\n");
        write(&root, "core/other/lib.rs", "fn d() {}\n");
        let ids: Vec<String> = ["core/x/y", "core/other", "core/x"]
            .map(str::to_string)
            .to_vec();
        let dest = base.join("in");
        let input = copy(&root, &ids, &[], &dest).unwrap();
        let ids: Vec<&str> = input.units.iter().map(|u| u.id.as_str()).collect();
        assert_eq!(ids, ["core/other", "core/x", "core/x/y"]);
        let outer = &input.units[1];
        let inner = &input.units[2];
        assert_eq!(outer.dir, "src/core/x");
        assert_eq!(
            outer.files,
            ["lib.rs", "y/build.toml", "y/lib.rs", "y/z/deep.rs"]
        );
        assert_eq!(inner.dir, "src/core/x/y");
        assert_eq!(inner.files, ["build.toml", "lib.rs", "z/deep.rs"]);
        assert_eq!(inner.host, root.join("core/x/y"));
        // One copy: nothing at src/core/x/y but the outer walk's.
        assert_eq!(
            input
                .manifest
                .keys()
                .filter(|k| k.ends_with("deep.rs"))
                .collect::<Vec<_>>(),
            ["src/core/x/y/z/deep.rs"]
        );
        assert_eq!(input.bytes, 4 * 10);
        // A link inside the nested feature is the outer's problem too.
        std::os::unix::fs::symlink("/etc", root.join("core/x/y/etc")).unwrap();
        let ids = ["core/x".to_string(), "core/x/y".to_string()];
        let input = copy(&root, &ids, &[], &base.join("in2")).unwrap();
        assert_eq!(input.units[0].rejected[0].0, "y/etc");
        assert_eq!(input.units[1].rejected[0].0, "etc");
    }

    #[test]
    fn a_nested_unit_below_a_name_the_walk_could_not_look_at_has_its_error() {
        let base = scratch("nested-unseen");
        let root = base.join("vendor");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        write(&root, "core/x/y/z/lib.rs", "fn b() {}\n");
        let ids = ["core/x".to_string(), "core/x/y/z".to_string()];
        tree::DENIED.set(vec!["y".into()]);
        let input = copy(&root, &ids, &[], &base.join("in"));
        tree::DENIED.take();
        let input = input.unwrap();
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied).to_string();
        let outer = BTreeMap::from([("y".to_string(), denied.clone())]);
        let inner = BTreeMap::from([(String::new(), denied)]);
        assert_eq!(input.units[0].errors, outer);
        assert_eq!(input.units[1].errors, inner);
        assert!(input.units[1].files.is_empty());
    }

    #[test]
    fn a_unit_that_holds_exemption_entries_is_config_invalid() {
        let base = scratch("allow");
        let root = base.join("vendor");
        write(&root, "oems/x/allow/unsafe.toml", "");
        let err = copy(
            &root,
            &["oems".to_string()],
            &["oems/x/allow".to_string()],
            &base.join("in"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("feature oems holds oems/x/allow/"));
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "config.invalid"
        );
        assert!(!base.join("in").exists());
        // A unit that is the directory, lies below it, or lies in a
        // member's: nothing is created, and the sentinel never copied.
        write(&root, "allow/f/manifest.toml", "");
        write(&root, "allow/f/lib.rs", "SENTINEL_ALLOW\n");
        write(&root, "oems/x/allow/g/lib.rs", "SENTINEL_ALLOW\n");
        let protected = ["allow".to_string(), "oems/x/allow".to_string()];
        for id in ["allow", "allow/f", "oems/x/allow", "oems/x/allow/g"] {
            let dest = base.join("in");
            let err = copy(&root, &[id.to_string()], &protected, &dest).unwrap_err();
            assert_eq!(
                crate::infra::error::error_report(&err).code,
                "config.invalid",
                "{id}: {err:#}"
            );
            assert!(
                format!("{err:#}").contains(&format!("feature {id} is in ")),
                "{id}: {err:#}"
            );
            assert!(!dest.exists(), "{id}");
        }
        // A sibling whose name only starts like it is a unit as any other.
        write(&root, "allowed/lib.rs", "fn a() {}\n");
        copy(
            &root,
            &["allowed".to_string()],
            &protected,
            &base.join("in"),
        )
        .unwrap();
    }

    #[test]
    fn a_unit_id_that_leaves_the_vendor_tree_copies_nothing() {
        let base = scratch("escape");
        let root = base.join("vendor");
        write(&root, "core/x/lib.rs", "fn a() {}\n");
        write(&base, "secret/key.rs", "SENTINEL\n");
        for id in [
            "../secret",
            "core/../../secret",
            "/secret",
            "core//x",
            "./core/x",
        ] {
            let dest = base.join("in");
            let err = copy(&root, &[id.to_string()], &[], &dest).unwrap_err();
            assert!(
                format!("{err:#}").contains("is not a feature ID"),
                "{id}: {err:#}"
            );
            assert!(!dest.exists(), "{id}");
        }
    }
}
