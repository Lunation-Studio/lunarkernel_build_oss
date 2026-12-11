// SPDX-License-Identifier: Apache-2.0
//! Reading one release from its remote, isolated as the provenance check
//! of `vendor lock` is ([`crate::build::provenance`]): a new bare
//! repository without templates, git with a cleaned environment, the URL
//! that git would use must be the URL itself, no HTTP redirects, and the
//! session stops at [`super::FETCH_BYTES`] or after [`FETCH_TIME`]. Nothing of
//! the release runs: only its objects are read.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::build::provenance::{Checker, Limits, Provenance, Scratch, TOO_MUCH_OUTPUT};

use super::{FETCH_TIME, MAX_FILE};

/// The most bytes of the tree listing that [`Fetched::paths`] reads: the
/// names of the entries with their modes and object IDs.
pub(crate) const MAX_LISTING: usize = 64 << 20;

/// Where the tag is fetched to in the temporary repository.
pub(crate) const FETCHED: &str = "refs/index/tag";

/// One entry of a commit's tree as `git ls-tree -r` lists it: a file, a
/// symbolic link or a submodule (gitlink); never a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    /// The git mode: 0o100644 or 0o100755 for a regular file, 0o120000
    /// for a symbolic link, 0o160000 for a submodule.
    pub(crate) mode: u32,
    /// The path as git names it, `/` between names; not checked.
    pub(crate) path: String,
}

impl Listed {
    /// Whether the entry is a regular file, which lunar reads as a file.
    pub(crate) fn is_regular(&self) -> bool {
        matches!(self.mode, 0o100644 | 0o100755)
    }
}

/// How much of a release's history is fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum History {
    /// The commit alone (`--depth=1`): enough to read its files.
    Shallow,
    /// The commit and every ancestor: what a local clone can take the
    /// objects from without becoming shallow itself.
    Full,
}

/// A release fetched into a temporary repository, which is removed when
/// this is dropped.
pub(crate) struct Fetched {
    checker: Checker,
    tmp: PathBuf,
    repo: PathBuf,
    /// The commit that the tag points to.
    pub(crate) commit: String,
    // Last: the repository goes after the checker is done with it.
    _scratch: Scratch,
}

/// Fetches the commit of `tag` from `url` (the URL as the index writes
/// it) with `history`, to [`FETCHED`], and checks that it is on the
/// remote's `main`, each temporary repository taking at most `bytes`
/// ([`super::FETCH_BYTES`]). Every failure is one sentence of lunar's own:
/// what git prints can hold a credential.
pub(crate) fn fetch_release(
    tmp: &Path,
    url: &str,
    tag: &str,
    bytes: u64,
    history: History,
) -> Result<Fetched, String> {
    let limits = Limits {
        bytes,
        deadline: Instant::now() + FETCH_TIME,
    };
    let checker = Checker::limited(limits, url);
    let scratch = Scratch::new(tmp).map_err(|_| NO_REPOSITORY.to_string())?;
    let repo = scratch.path().join("repo.git");
    let repo_arg = repo.to_str().ok_or(NO_REPOSITORY)?.to_string();
    let run = |args: &[&str], failed: &'static str| {
        checker
            .run(tmp, Some(&repo), args, failed)
            .map_err(str::to_string)
    };
    checker
        .run(
            tmp,
            None,
            &["init", "-q", "--bare", "--template=", "--", &repo_arg],
            NO_REPOSITORY,
        )
        .map_err(str::to_string)?;
    let resolved = run(&["ls-remote", "--get-url", "--", url], UNRESOLVED)?;
    if String::from_utf8_lossy(&resolved.stdout).trim() != url {
        return Err(REWRITTEN.to_string());
    }
    let wanted = format!("refs/tags/{tag}");
    // The peeled line of an annotated or signed tag is listed only when it
    // is asked for by its own name.
    let peeled = format!("{wanted}^{{}}");
    let listed = run(&["ls-remote", "--", url, &wanted, &peeled], UNREACHABLE)?;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let advertised = |name: &str| {
        listed.lines().find_map(|line| {
            let (id, found) = line.split_once('\t')?;
            (found == name).then(|| id.to_ascii_lowercase())
        })
    };
    let Some(expected) = advertised(&peeled).or_else(|| advertised(&wanted)) else {
        return Err(format!("the remote has no tag {tag}"));
    };
    let refspec = format!("+{wanted}:{FETCHED}");
    let mut args = vec!["fetch", "-q"];
    if history == History::Shallow {
        args.push("--depth=1");
    }
    args.extend([
        "--no-tags",
        "--no-auto-gc",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
        url,
        &refspec,
    ]);
    run(&args, NOT_FETCHED)?;
    let commit = run(
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("{FETCHED}^{{commit}}"),
        ],
        NOT_A_COMMIT,
    )
    .map_err(|_| format!("tag {tag} does not point to a commit"))?;
    let commit = String::from_utf8_lossy(&commit.stdout).trim().to_string();
    if commit != expected {
        return Err(format!(
            "tag {tag} changed while it was read (the remote advertised {expected}, the fetch gave {commit}); run the check again"
        ));
    }
    // The check's own repository gets what this one left of the bytes, so
    // that both together stay within them.
    let left = Limits {
        bytes: bytes.saturating_sub(crate::build::provenance::tree_size(&repo)),
        ..limits
    };
    match Checker::limited(left, url).check(tmp, url, &commit) {
        Provenance::OnMain => {}
        Provenance::NotOnMain => {
            return Err(format!(
                "commit {commit} of tag {tag} is not on the main branch of the URL; a release is a tag on main"
            ));
        }
        Provenance::Unverifiable { reason } => {
            return Err(format!(
                "whether commit {commit} of tag {tag} is on the main branch could not be checked: {reason}"
            ));
        }
    }
    Ok(Fetched {
        checker,
        tmp: tmp.to_path_buf(),
        repo,
        commit,
        _scratch: scratch,
    })
}

impl Fetched {
    /// The temporary repository, whose [`FETCHED`] is the tag; removed
    /// when this is dropped.
    pub(crate) fn repo(&self) -> &Path {
        &self.repo
    }

    /// The bytes of the file `path` of the commit; `None` when the commit
    /// has nothing there. Anything but a regular file (a link, a
    /// directory, a submodule) or a file over [`MAX_FILE`] is an error.
    pub(crate) fn read(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let listed = self
            .checker
            .run(
                &self.tmp,
                Some(&self.repo),
                &[
                    "--literal-pathspecs",
                    "ls-tree",
                    "-z",
                    "-l",
                    &self.commit,
                    "--",
                    path,
                ],
                NOT_READ,
            )
            .map_err(str::to_string)?;
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        let Some(record) = listed
            .split('\0')
            .find(|r| r.split_once('\t').is_some_and(|(_, p)| p == path))
        else {
            return Ok(None);
        };
        let meta = record.split_once('\t').map_or("", |(meta, _)| meta);
        let fields: Vec<&str> = meta.split_whitespace().collect();
        let [mode, kind, object, size] = fields[..] else {
            return Err(NOT_READ.to_string());
        };
        if kind != "blob" || !matches!(mode, "100644" | "100755") {
            return Err(format!("{path} is not a regular file"));
        }
        if size.parse::<u64>().map_or(true, |size| size > MAX_FILE) {
            return Err(format!("{path} is larger than {MAX_FILE} bytes"));
        }
        let output = self
            .checker
            .run(
                &self.tmp,
                Some(&self.repo),
                &["cat-file", "blob", object],
                NOT_READ,
            )
            .map_err(str::to_string)?;
        Ok(Some(output.stdout))
    }

    /// Every entry of the commit's tree that is not a directory (regular
    /// files, symbolic links and submodules), with its mode, in git's
    /// order; at most [`MAX_LISTING`] bytes of listing. The names are as
    /// git stores them: a crafted tree can hold names such as `..`.
    pub(crate) fn paths(&self) -> Result<Vec<Listed>, String> {
        let listed = self
            .checker
            .run_capped(
                &self.tmp,
                Some(&self.repo),
                &["--literal-pathspecs", "ls-tree", "-r", "-z", &self.commit],
                MAX_LISTING,
                NOT_LISTED,
            )
            .map_err(|reason| {
                if reason == TOO_MUCH_OUTPUT {
                    format!(
                        "the list of the files of the release takes more than {MAX_LISTING} bytes, more than the index reads"
                    )
                } else {
                    reason.to_string()
                }
            })?;
        listed
            .stdout
            .split(|b| *b == 0)
            .filter(|record| !record.is_empty())
            .map(|record| {
                // `<mode> <type> <object>\t<path>`: the path is the rest,
                // whatever it holds.
                let tab = record.iter().position(|b| *b == b'\t');
                let mode = tab
                    .and_then(|tab| record[..tab].split(|b| *b == b' ').next())
                    .and_then(|mode| std::str::from_utf8(mode).ok())
                    .and_then(|mode| u32::from_str_radix(mode, 8).ok());
                match (tab, mode) {
                    (Some(tab), Some(mode)) => Ok(Listed {
                        mode,
                        path: String::from_utf8_lossy(&record[tab + 1..]).into_owned(),
                    }),
                    _ => Err(NOT_LISTED.to_string()),
                }
            })
            .collect()
    }
}

const NO_REPOSITORY: &str = "a temporary repository could not be created";
const UNRESOLVED: &str = "git could not resolve the URL";
const REWRITTEN: &str = "the URL is rewritten by git configuration";
const UNREACHABLE: &str = "the repository could not be reached";
const NOT_FETCHED: &str = "the tag could not be fetched";
const NOT_A_COMMIT: &str = "the tag does not point to a commit";
const NOT_READ: &str = "a file of the release could not be read";
const NOT_LISTED: &str = "the files of the release could not be listed";
