// SPDX-License-Identifier: Apache-2.0
//! The files of an index repository, from its working tree or from a
//! commit of it, with the limits of the index applied while reading.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};

use crate::build::problem::{Problem, codes};
use crate::infra::error::ConfigError;
use crate::infra::git;

use super::{DERIVED_DIR, INDEX_FILE, MAX_ENTRIES, MAX_FILE, MAX_TOTAL, VENDORS_DIR};

/// One file of the index: its path from the repository root and its text.
#[derive(Debug, Clone)]
pub(crate) struct File {
    pub(crate) path: String,
    pub(crate) text: String,
}

/// What the index holds: `index.toml`, and the files of `vendors/` and
/// `derived/` by the name before `.toml`. Files that break the layout or
/// the limits are left out with a problem each.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) index: Option<File>,
    pub(crate) vendors: BTreeMap<String, File>,
    pub(crate) derived: BTreeMap<String, File>,
    pub(crate) problems: Vec<Problem>,
    total: u64,
    /// The names listed in `vendors/` and `derived/`: past
    /// [`MAX_ENTRIES`], no more of a directory is read.
    listed: [usize; 2],
}

fn problem(file: &str, message: impl Into<String>) -> Problem {
    Problem::new(codes::E_INDEX, None, file, message)
}

impl Snapshot {
    /// The index in the working tree at `root`. Links and anything else
    /// that is not a regular file are refused, so that the check reads the
    /// files that the repository holds.
    pub(crate) fn working(root: &Path) -> Result<Self> {
        let mut out = Self::default();
        let index = root.join(INDEX_FILE);
        match fs::symlink_metadata(&index) {
            Ok(meta) if meta.is_file() => {
                if let Some(text) = out.take(INDEX_FILE, meta.len(), || read_capped(&index))? {
                    out.index = Some(File {
                        path: INDEX_FILE.to_string(),
                        text,
                    });
                }
            }
            Ok(_) => out
                .problems
                .push(problem(INDEX_FILE, "index.toml must be a regular file")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read {}", index.display()));
            }
        }
        for dir in [VENDORS_DIR, DERIVED_DIR] {
            let path = root.join(dir);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    out.problems
                        .push(problem(dir, format!("{dir} must be a directory")));
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot read {}", path.display()));
                }
            }
            let mut names = Vec::new();
            for entry in
                fs::read_dir(&path).with_context(|| format!("cannot read {}", path.display()))?
            {
                let entry = entry.with_context(|| format!("cannot read {}", path.display()))?;
                names.push(entry.file_name());
            }
            names.sort();
            for name in names {
                if !out.listed(dir) {
                    continue;
                }
                let Some(name) = name.to_str().map(str::to_string) else {
                    out.problems.push(problem(
                        dir,
                        format!("{dir}/ holds a name that is not UTF-8"),
                    ));
                    continue;
                };
                let file = format!("{dir}/{name}");
                let full = path.join(&name);
                let meta = fs::symlink_metadata(&full)
                    .with_context(|| format!("cannot read {}", full.display()))?;
                if !meta.is_file() {
                    out.problems.push(problem(
                        &file,
                        format!(
                            "{dir}/ holds only <id>.toml files, and {name} is not a regular file"
                        ),
                    ));
                    continue;
                }
                out.add(dir, &name, &file, meta.len(), || read_capped(&full))?;
            }
        }
        out.limit_entries();
        Ok(out)
    }

    /// The index at the commit `rev` of the repository at `root`, read
    /// from git objects without the caller's replace refs or alternates.
    pub(crate) fn at(root: &Path, rev: &str, tmp: &Path) -> Result<Self> {
        let commit = git::locked_output(
            tmp,
            root,
            &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")],
        )
        .map_err(|_| {
            ConfigError::new(format!("--base {rev} names no commit of {}", root.display()))
                .with_code("cli.argument_invalid")
                .with_hint("pass a commit of the index repository; in CI, fetch the base commit first (git fetch origin <sha>)")
                .with_next("git log --oneline -1")
        })?;
        let commit = String::from_utf8_lossy(&commit).trim().to_string();
        let listing = git::locked_output(
            tmp,
            root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                "-l",
                &commit,
                "--",
                INDEX_FILE,
                VENDORS_DIR,
                DERIVED_DIR,
            ],
        )
        .with_context(|| format!("cannot list the index at {commit}"))?;
        let mut out = Self::default();
        for record in listing.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let record = String::from_utf8_lossy(record);
            let Some((meta, path)) = record.split_once('\t') else {
                continue;
            };
            let fields: Vec<&str> = meta.split_whitespace().collect();
            let [mode, kind, object, size] = fields[..] else {
                continue;
            };
            let regular = kind == "blob" && matches!(mode, "100644" | "100755");
            let size: u64 = size.parse().unwrap_or(u64::MAX);
            let read = || {
                git::locked_output(tmp, root, &["cat-file", "blob", object])
                    .with_context(|| format!("cannot read {path} at {commit}"))
            };
            if path == INDEX_FILE {
                if !regular {
                    out.problems
                        .push(problem(INDEX_FILE, "index.toml must be a regular file"));
                } else if let Some(text) = out.take(INDEX_FILE, size, read)? {
                    out.index = Some(File {
                        path: INDEX_FILE.to_string(),
                        text,
                    });
                }
                continue;
            }
            let Some((dir, name)) = path.split_once('/') else {
                continue;
            };
            if !out.listed(dir) {
                continue;
            }
            if !regular || name.contains('/') {
                out.problems.push(problem(
                    path,
                    format!("{dir}/ holds only <id>.toml files, and {name} is not one"),
                ));
                continue;
            }
            out.add(dir, name, path, size, read)?;
        }
        out.limit_entries();
        Ok(out)
    }

    /// Takes the file `name` of `dir` (`vendors` or `derived`).
    fn add(
        &mut self,
        dir: &str,
        name: &str,
        file: &str,
        size: u64,
        read: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<()> {
        let Some(stem) = name.strip_suffix(".toml") else {
            self.problems.push(problem(
                file,
                format!("{dir}/ holds only <id>.toml files, and {name} is not one"),
            ));
            return Ok(());
        };
        if let Some(text) = self.take(file, size, read)? {
            let file = File {
                path: file.to_string(),
                text,
            };
            let files = if dir == VENDORS_DIR {
                &mut self.vendors
            } else {
                &mut self.derived
            };
            files.insert(stem.to_string(), file);
        }
        Ok(())
    }

    /// The text of a file of `size` bytes, or `None` with a problem when it
    /// is over a limit or not UTF-8.
    fn take(
        &mut self,
        file: &str,
        size: u64,
        read: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Option<String>> {
        if size > MAX_FILE {
            self.problems.push(problem(
                file,
                format!("the file is larger than {} bytes", MAX_FILE),
            ));
            return Ok(None);
        }
        let before = self.total;
        self.total = self.total.saturating_add(size);
        if self.total > MAX_TOTAL {
            // Said once, at the first file that is not read.
            if before <= MAX_TOTAL {
                self.problems.push(problem(
                    file,
                    format!(
                        "the index is larger than {} bytes; the files from here on are not read",
                        MAX_TOTAL
                    ),
                ));
            }
            return Ok(None);
        }
        let bytes = read()?;
        if bytes.len() as u64 > MAX_FILE {
            self.problems.push(problem(
                file,
                format!("the file is larger than {} bytes", MAX_FILE),
            ));
            return Ok(None);
        }
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(_) => {
                self.problems
                    .push(problem(file, "the file is not UTF-8".to_string()));
                Ok(None)
            }
        }
    }

    /// Counts one more name listed in `dir`; `false` once the directory
    /// has more than [`MAX_ENTRIES`], whose files are then not read.
    fn listed(&mut self, dir: &str) -> bool {
        let count = &mut self.listed[usize::from(dir != VENDORS_DIR)];
        *count += 1;
        *count <= MAX_ENTRIES
    }

    fn limit_entries(&mut self) {
        let [vendors, derived] = self.listed;
        if vendors > MAX_ENTRIES {
            self.problems.push(problem(
                VENDORS_DIR,
                format!("the index has {vendors} entries; it may have at most {MAX_ENTRIES}"),
            ));
        }
        if derived > MAX_ENTRIES {
            self.problems.push(problem(
                DERIVED_DIR,
                format!("{DERIVED_DIR}/ has {derived} files; it may have at most {MAX_ENTRIES}"),
            ));
        }
    }
}

/// The bytes of the regular file at `path`, at most one byte more than
/// [`MAX_FILE`], so that a file that grew after its size was read cannot
/// make the check read more.
fn read_capped(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut bytes))
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(bytes)
}
