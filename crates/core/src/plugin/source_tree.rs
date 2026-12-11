//! Raw source files as seen by a command plugin and by the vendor index.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::build::index::{VendorIndex, cat_files};
use crate::infra::git;

use super::tree;

/// The original source of both the read-only copy and the vendor index.
pub(super) enum Tree {
    Dir(PathBuf),
    Commit { repo: PathBuf, commit: String },
}

impl Tree {
    /// This source indexed as one repository, its `requires` not
    /// resolved yet ([`crate::build::vendor::one_repository`] does).
    pub fn part(&self, tmp: &Path) -> Result<crate::build::index::Part> {
        match self {
            Self::Dir(dir) => VendorIndex::part_from_dir(dir),
            Self::Commit { repo, commit } => VendorIndex::part_from_commit(tmp, repo, commit),
        }
    }

    /// Lays out exactly the files of this source, independently of git archive attributes.
    pub fn layout(&self, tmp: &Path, dest: &Path) -> Result<()> {
        fs::create_dir_all(dest).with_context(|| format!("cannot create {}", dest.display()))?;
        match self {
            Self::Commit { repo, commit } => {
                let listing = git::locked_tree(tmp, repo, commit).with_context(|| {
                    format!(
                        "cannot list the files of commit {commit} in {}",
                        repo.display()
                    )
                })?;
                let files = commit_files(&listing, commit)?;
                for batch in files.chunks(128) {
                    let paths: Vec<_> = batch.iter().map(|(path, _)| path.clone()).collect();
                    let mut contents = cat_files(tmp, repo, commit, &paths)?;
                    for (path, executable) in batch {
                        write_file(dest, path, *executable, |file| {
                            use std::io::Write as _;
                            file.write_all(
                                &contents.remove(path).context("git omitted a listed file")?,
                            )?;
                            Ok(())
                        })?;
                    }
                }
            }
            Self::Dir(dir) => {
                let root = tree::open_dir(dir)
                    .with_context(|| format!("cannot open {}", dir.display()))?;
                let git_tree = dir.join(".git").try_exists()?;
                let files = if git_tree {
                    let listing = git::run_in_bytes(
                        tmp,
                        dir,
                        &[
                            "ls-files",
                            "-z",
                            "--cached",
                            "--others",
                            "--exclude-standard",
                        ],
                    )
                    .with_context(|| format!("cannot list the files of {}", dir.display()))?;
                    let mut paths = records(&listing)
                        .map(path_string)
                        .collect::<Result<Vec<_>>>()?;
                    paths.sort_unstable();
                    unique(paths.iter().map(String::as_str))?;
                    paths
                } else {
                    let mut paths = Vec::new();
                    walk(&root, "", &mut paths)?;
                    paths
                };
                for path in files {
                    let mut source = match open_working_file(&root, &path) {
                        Ok(file) => file,
                        Err(error) if git_tree && error.kind() == io::ErrorKind::NotFound => {
                            continue;
                        }
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("{}", dir.join(&path).display()));
                        }
                    };
                    let executable = source.metadata()?.permissions().mode() & 0o100 != 0;
                    write_file(dest, &path, executable, |file| {
                        io::copy(&mut source, file).with_context(|| {
                            format!("cannot read {}", dir.join(&path).display())
                        })?;
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    }
}

fn write_file(
    dest: &Path,
    path: &str,
    executable: bool,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let target = dest.join(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("cannot create {}", target.display()))?;
    write(&mut file).with_context(|| format!("cannot copy source file {path:?}"))?;
    file.set_permissions(Permissions::from_mode(if executable {
        0o755
    } else {
        0o644
    }))
    .with_context(|| format!("cannot set the mode of {}", target.display()))?;
    Ok(())
}

fn records(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
}

fn path_string(bytes: &[u8]) -> Result<String> {
    let path = std::str::from_utf8(bytes).with_context(|| {
        format!(
            "source path {:?} is not valid UTF-8 (bytes {bytes:?})",
            String::from_utf8_lossy(bytes)
        )
    })?;
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        bail!("source path {path:?} is not a relative file path");
    }
    Ok(path.to_string())
}

fn unique<'a>(paths: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut previous = None;
    for path in paths {
        if previous == Some(path) {
            bail!("duplicate source path {path:?}");
        }
        previous = Some(path);
    }
    Ok(())
}

fn commit_files(listing: &[u8], commit: &str) -> Result<Vec<(String, bool)>> {
    let mut files = Vec::new();
    for entry in git::tree_entries(listing) {
        let (mode, path) = entry?;
        let path = path_string(path)?;
        let executable = match mode {
            b"100644" => false,
            b"100755" => true,
            b"120000" => bail!(
                "{path} is a symbolic link in commit {commit}; exported files are never links"
            ),
            _ => bail!("{path} in commit {commit} is not a regular file"),
        };
        files.push((path, executable));
    }
    files.sort_unstable();
    unique(files.iter().map(|(path, _)| path.as_str()))?;
    Ok(files)
}

fn walk(dir: &File, prefix: &str, paths: &mut Vec<String>) -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    for entry in fs::read_dir(tree::descriptor_path(dir))? {
        let entry = entry?;
        let name = entry.file_name();
        if prefix.is_empty() && name == ".git" {
            continue;
        }
        let path = format!("{prefix}{}", path_string(name.as_bytes())?);
        if entry.file_type()?.is_dir() {
            let child = tree::open_child(dir, &name, true)
                .with_context(|| format!("cannot open {path:?}"))?;
            walk(&child, &format!("{path}/"), paths)?;
        } else {
            paths.push(path);
        }
    }
    Ok(())
}

fn open_working_file(root: &File, path: &str) -> io::Result<File> {
    let mut dir = root.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return tree::open_regular(&dir, OsStr::new(part));
        }
        let name = OsStr::new(part);
        dir = tree::open_child(&dir, name, true).map_err(|error| {
            if fs::symlink_metadata(tree::child_path(&dir, name))
                .is_ok_and(|meta| meta.is_symlink())
            {
                io::Error::other(format!("directory component {part:?} is a symbolic link"))
            } else {
                error
            }
        })?;
    }
    Err(io::Error::from(io::ErrorKind::InvalidInput))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::home::Home;
    use crate::plugin::v2::RunDir;

    fn scratch(name: &str) -> RunDir {
        let home = Home::new(
            std::env::temp_dir().join(format!("lunar-source-test-{}", std::process::id())),
        );
        RunDir::new(&home, "test", name).unwrap()
    }

    #[test]
    fn commit_layout_uses_raw_git_modes_and_blobs() {
        let run = scratch("raw");
        let repo = &run.path;
        let git = |args: &[&str]| git::run_in(&run.parent, repo, args).unwrap();
        git(&["init"]);
        fs::write(
            repo.join(".gitattributes"),
            "ignored export-ignore\nprogram export-subst\n",
        )
        .unwrap();
        fs::write(repo.join("ignored"), "included").unwrap();
        fs::write(repo.join("program"), "$Format:%H$\n").unwrap();
        fs::write(repo.join("line\nbreak"), "literal path").unwrap();
        fs::set_permissions(repo.join("program"), Permissions::from_mode(0o755)).unwrap();
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "raw",
        ]);
        let commit = git(&["rev-parse", "HEAD"]);
        let dest = run.parent.join("layout");
        Tree::Commit {
            repo: repo.clone(),
            commit: commit.clone(),
        }
        .layout(&run.parent, &dest)
        .unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("program")).unwrap(),
            "$Format:%H$\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join("ignored")).unwrap(),
            "included"
        );
        assert_eq!(
            fs::read_to_string(dest.join("line\nbreak")).unwrap(),
            "literal path"
        );
        assert_eq!(
            fs::metadata(dest.join("program"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(dest.join("ignored"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{commit},submodule"),
        ]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "gitlink",
        ]);
        let gitlink = git(&["rev-parse", "HEAD"]);
        git(&["replace", &commit, &gitlink]);
        Tree::Commit {
            repo: repo.clone(),
            commit,
        }
        .layout(&run.parent, &run.parent.join("pinned"))
        .unwrap();
        let tree = Tree::Commit {
            repo: repo.clone(),
            commit: gitlink,
        };
        assert!(
            format!(
                "{:#}",
                tree.layout(&run.parent, &run.parent.join("bad"))
                    .unwrap_err()
            )
            .contains("submodule")
        );
        git(&["rm", "--cached", "submodule"]);
        std::os::unix::fs::symlink("program", repo.join("link")).unwrap();
        git(&["add", "link"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "link",
        ]);
        let tree = Tree::Commit {
            repo: repo.clone(),
            commit: git(&["rev-parse", "HEAD"]),
        };
        assert!(
            format!(
                "{:#}",
                tree.layout(&run.parent, &run.parent.join("bad"))
                    .unwrap_err()
            )
            .contains("link is a symbolic link")
        );
    }

    #[test]
    fn working_layout_uses_git_index_and_rejects_unusable_files() {
        use std::os::unix::ffi::OsStringExt as _;
        let run = scratch("working");
        let repo = &run.path;
        let git = |args: &[&str]| git::run_in(&run.parent, repo, args).unwrap();
        git(&["init"]);
        fs::write(repo.join(".gitignore"), "ignored\n").unwrap();
        for path in ["tracked", "untracked", "ignored", "deleted"] {
            fs::write(repo.join(path), path).unwrap();
        }
        git(&["add", "tracked", "deleted"]);
        fs::remove_file(repo.join("deleted")).unwrap();
        fs::set_permissions(repo.join("untracked"), Permissions::from_mode(0o711)).unwrap();
        let dest = run.parent.join("layout");
        let tree = Tree::Dir(repo.clone());
        tree.layout(&run.parent, &dest).unwrap();
        assert_eq!(fs::read_to_string(dest.join("tracked")).unwrap(), "tracked");
        assert_eq!(
            fs::metadata(dest.join("untracked"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        for missing in [".git", "ignored", "deleted"] {
            assert!(!dest.join(missing).exists(), "{missing}");
        }
        let invalid = repo.join(std::ffi::OsString::from_vec(b"invalid-\xff".to_vec()));
        fs::write(&invalid, "data").unwrap();
        assert!(
            format!(
                "{:#}",
                tree.layout(&run.parent, &run.parent.join("bad"))
                    .unwrap_err()
            )
            .contains("not valid UTF-8")
        );
        fs::remove_file(invalid).unwrap();
        let plain = run.parent.join("plain");
        fs::create_dir(&plain).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(plain.join("fifo"))
                .status()
                .unwrap()
                .success()
        );
        assert!(
            format!(
                "{:#}",
                Tree::Dir(plain)
                    .layout(&run.parent, &run.parent.join("bad"))
                    .unwrap_err()
            )
            .contains("fifo: not a regular file")
        );
        assert!(
            commit_files(b"100644 blob object\tpath\0".repeat(2).as_slice(), "commit")
                .unwrap_err()
                .to_string()
                .contains("duplicate source path")
        );
    }
}
