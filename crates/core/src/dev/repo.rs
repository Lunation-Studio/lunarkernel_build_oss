use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, ensure};

use crate::infra::git;

pub(super) const BRANCH: &str = "refs/heads/lunar-dev";
pub(super) const BASE_TAG: &str = "refs/tags/lunar-base";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Trailer {
    Patch,
    Feature,
    Base,
}

impl Trailer {
    fn from_key(key: &[u8]) -> Option<Self> {
        [Self::Patch, Self::Feature, Self::Base]
            .into_iter()
            .find(|trailer| key.eq_ignore_ascii_case(trailer.key().as_bytes()))
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Patch => "Lunar-Patch",
            Self::Feature => "Lunar-Feature",
            Self::Base => "Lunar-Base",
        }
    }
}

pub(super) struct Commit {
    pub(super) sha: String,
    pub(super) parents: Vec<String>,
    pub(super) tree: String,
    pub(super) subject: String,
    pub(super) trailers: Vec<(Trailer, String)>,
}

impl Commit {
    pub(super) fn log(repo: &Repo, range: &str, reverse: bool) -> Result<Vec<Self>> {
        let mut args = vec![
            "log",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--topo-order",
        ];
        if reverse {
            args.push("--reverse");
        } else {
            args.push("-1");
        }
        args.extend([
            "--format=%H%x00%P%x00%T%x00%s%x00%(trailers:key=Lunar-Patch,key=Lunar-Feature,key=Lunar-Base,separator=%x0a,unfold=true)",
            range,
            "--",
        ]);
        let bytes = repo.bytes(&args)?;
        let mut fields = bytes.split(|byte| *byte == 0);
        let mut commits = Vec::new();
        while let Some(sha) = fields.next().filter(|sha| !sha.is_empty()) {
            let mut field = || fields.next().context("incomplete git log record");
            commits.push(Self {
                sha: String::from_utf8(sha.to_vec())?,
                parents: std::str::from_utf8(field()?)?
                    .split_ascii_whitespace()
                    .map(str::to_string)
                    .collect(),
                tree: String::from_utf8(field()?.to_vec())?,
                subject: String::from_utf8_lossy(field()?).into_owned(),
                trailers: trailers(field()?),
            });
        }
        Ok(commits)
    }
}

pub(super) struct Actor {
    name: Vec<u8>,
    email: Vec<u8>,
    date: Vec<u8>,
}

impl Actor {
    pub(super) fn lunar(date: &str) -> Self {
        Self {
            name: b"lunar dev".to_vec(),
            email: b"dev@lunar.invalid".to_vec(),
            date: date.as_bytes().to_vec(),
        }
    }

    fn parse(line: &[u8]) -> Result<Self> {
        let email_end = line
            .iter()
            .rposition(|byte| *byte == b'>')
            .context("missing git email")?;
        let email_start = line[..email_end]
            .windows(2)
            .rposition(|pair| pair == b" <")
            .context("missing git name")?;
        let mut date = b"@".to_vec();
        date.extend_from_slice(line[email_end + 1..].trim_ascii_start());
        Ok(Self {
            name: line[..email_start].to_vec(),
            email: line[email_start + 2..email_end].to_vec(),
            date,
        })
    }
}

pub(super) struct Message {
    pub(super) text: Vec<u8>,
    pub(super) author: Actor,
    pub(super) committer: Actor,
}

pub(super) struct Repo {
    pub(super) dir: PathBuf,
    pub(super) tmp: PathBuf,
}

impl Repo {
    pub(super) fn git_dir(&self) -> PathBuf {
        self.dir.join(".git")
    }

    fn options<'a>(args: &[&'a str]) -> Vec<&'a str> {
        let mut full = vec![
            "--no-replace-objects",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ];
        full.extend_from_slice(args);
        full
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut full = vec!["-C", path(&self.dir)];
        full.extend(Self::options(args));
        git::command(&self.tmp, &full)
    }

    pub(super) fn bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        git::run_in_bytes(&self.tmp, &self.dir, &Self::options(args))
    }

    pub(super) fn text(&self, args: &[&str]) -> Result<String> {
        text(self.bytes(args)?)
    }

    pub(super) fn optional(&self, args: &[&str]) -> Result<Option<String>> {
        let output = self.command(args).output().context("cannot run git")?;
        match output.status.code() {
            Some(0) => Ok(Some(text(output.stdout)?)),
            Some(1) => Ok(None),
            _ => Err(git::failure(args, output.status, &output.stderr)),
        }
    }

    pub(super) fn head(&self) -> Result<String> {
        self.text(&["rev-parse", "--verify", "HEAD"])
    }

    pub(super) fn branch(&self) -> Result<Option<String>> {
        self.optional(&["symbolic-ref", "-q", "HEAD"])
    }

    pub(super) fn ancestor(&self, first: &str, second: &str) -> Result<bool> {
        Ok(self
            .optional(&["merge-base", "--is-ancestor", first, second])?
            .is_some())
    }

    pub(super) fn update(&self, branch: &str, new: &str, old: &str) -> Result<()> {
        self.bytes(&["update-ref", branch, new, old])?;
        Ok(())
    }

    pub(super) fn seed(&self, bare: &Path, tag: &str, base: &str) -> Result<()> {
        self.bytes(&["init", "-q", "--initial-branch=lunar-dev"])?;
        let refspec = format!("refs/tags/{tag}:refs/tags/{tag}");
        self.bytes(&[
            "fetch",
            "-q",
            "--depth=1",
            "--no-tags",
            path(bare),
            &refspec,
        ])?;
        self.bytes(&["checkout", "-q", "-B", "lunar-dev", base])?;
        self.bytes(&["update-ref", BASE_TAG, base])?;
        Ok(())
    }

    pub(super) fn status(&self) -> Result<(bool, Vec<String>)> {
        let data = self.bytes(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let mut tracked = false;
        let mut untracked = Vec::new();
        let mut records = data
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty());
        while let Some(record) = records.next() {
            if let Some(name) = record.strip_prefix(b"?? ") {
                untracked.push(String::from_utf8_lossy(name).into_owned());
            } else {
                tracked = true;
                if record
                    .get(..2)
                    .is_some_and(|flags| flags.contains(&b'R') || flags.contains(&b'C'))
                {
                    records.next();
                }
            }
        }
        let in_progress = [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
        ]
        .iter()
        .any(|name| self.git_dir().join(name).exists());
        Ok((tracked || in_progress, untracked))
    }

    /// Tracked files marked assume-unchanged or skip-worktree: `git status`
    /// does not show their edits.
    pub(super) fn hidden(&self) -> Result<Vec<String>> {
        let data = self.bytes(&["ls-files", "-v", "-z"])?;
        Ok(data
            .split(|byte| *byte == 0)
            .filter_map(|record| {
                let (&tag, name) = record.split_first()?;
                let name = name.strip_prefix(b" ")?;
                (tag.is_ascii_lowercase() || tag == b'S')
                    .then(|| String::from_utf8_lossy(name).into_owned())
            })
            .collect())
    }

    pub(super) fn apply(&self, file: &Path, index: Option<&Path>) -> Result<()> {
        let flag = if index.is_some() {
            "--cached"
        } else {
            "--index"
        };
        self.index_command(
            index,
            &["apply", flag, "--whitespace=nowarn", "--", path(file)],
        )?;
        Ok(())
    }

    pub(super) fn read_tree(&self, index: &Path, tree: &str) -> Result<()> {
        self.index_command(Some(index), &["read-tree", tree])?;
        Ok(())
    }

    pub(super) fn write_tree(&self, index: Option<&Path>) -> Result<String> {
        text(self.index_command(index, &["write-tree"])?)
    }

    pub(super) fn delete(&self, index: Option<&Path>, files: &[String]) -> Result<()> {
        if !files.is_empty() {
            let mut args = if index.is_some() {
                vec!["update-index", "--force-remove", "--"]
            } else {
                vec!["rm", "-q", "--"]
            };
            args.extend(files.iter().map(String::as_str));
            self.index_command(index, &args)?;
        }
        Ok(())
    }

    fn index_command(&self, index: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
        let mut full = vec!["-c", "core.splitIndex=false"];
        full.extend_from_slice(args);
        let mut command = self.command(&full);
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        checked(args, command)
    }

    pub(super) fn message(&self, sha: &str) -> Result<Message> {
        let raw = self.bytes(&["cat-file", "commit", sha])?;
        let split = raw
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .context("git commit has no message separator")?;
        let mut headers = raw[..split].split(|byte| *byte == b'\n');
        let author = headers
            .find_map(|line| line.strip_prefix(b"author "))
            .context("git commit has no author")?;
        let committer = headers
            .find_map(|line| line.strip_prefix(b"committer "))
            .context("git commit has no committer")?;
        Ok(Message {
            text: raw[split + 2..].to_vec(),
            author: Actor::parse(author)?,
            committer: Actor::parse(committer)?,
        })
    }

    pub(super) fn mail(
        &self,
        scratch: &Scratch,
        patch: &Path,
        display: &str,
        date: &str,
    ) -> Result<Message> {
        let body = scratch.join("mail-body");
        let diff = scratch.join("mail-diff");
        let args = ["mailinfo", "-b", path(&body), path(&diff)];
        let mut command = self.command(&args);
        command
            .stdin(File::open(patch).with_context(|| format!("cannot read {}", patch.display()))?);
        let info = checked(&args, command)?;
        let fields = info.split(|byte| *byte == b'\n');
        let field = |prefix: &[u8]| {
            fields
                .clone()
                .find_map(|line| line.strip_prefix(prefix))
                .map(<[u8]>::trim_ascii)
                .filter(|value| !value.is_empty())
        };
        let mut author = Actor::lunar(date);
        if let Some(value) = field(b"Author:") {
            author.name = value.to_vec();
        }
        if let Some(value) = field(b"Email:") {
            author.email = value.to_vec();
        }
        if let Some(value) = field(b"Date:") {
            author.date = value.to_vec();
        }
        let stem = Path::new(display)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(display);
        let subject = stem
            .split_once('-')
            .filter(|(prefix, _)| {
                !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit())
            })
            .map_or(stem, |(_, subject)| subject);
        let mut message = field(b"Subject:").unwrap_or(subject.as_bytes()).to_vec();
        message.extend_from_slice(b"\n\n");
        message.extend_from_slice(&fs::read(body)?);
        let committer = Actor {
            name: author.name.clone(),
            email: author.email.clone(),
            date: author.date.clone(),
        };
        Ok(Message {
            text: message,
            author,
            committer,
        })
    }

    pub(super) fn owns_message(&self, scratch: &Scratch, message: &[u8]) -> Result<bool> {
        let file = scratch.write("message", message)?;
        let parsed = self.bytes(&[
            "-c",
            "trailer.separators=:",
            "interpret-trailers",
            "--parse",
            "--no-divider",
            path(&file),
        ])?;
        Ok(!trailers(&parsed).is_empty())
    }

    pub(super) fn add_trailer(
        &self,
        scratch: &Scratch,
        message: &[u8],
        kind: Trailer,
        value: &str,
    ) -> Result<Vec<u8>> {
        let file = scratch.write("message", message)?;
        self.bytes(&[
            "-c",
            "trailer.separators=:",
            "interpret-trailers",
            "--no-divider",
            "--trailer",
            &format!("{}: {value}", kind.key()),
            path(&file),
        ])
    }

    pub(super) fn commit(
        &self,
        scratch: &Scratch,
        parent: &str,
        tree: &str,
        message: &Message,
    ) -> Result<String> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let file = scratch.write("message", &message.text)?;
        let args = [
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            tree,
            "-p",
            parent,
            "-F",
            path(&file),
        ];
        let mut command = self.command(&args);
        for (names, actor) in [
            (
                ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_DATE"],
                &message.author,
            ),
            (
                [
                    "GIT_COMMITTER_NAME",
                    "GIT_COMMITTER_EMAIL",
                    "GIT_COMMITTER_DATE",
                ],
                &message.committer,
            ),
        ] {
            for (name, value) in names
                .into_iter()
                .zip([&actor.name, &actor.email, &actor.date])
            {
                command.env(name, OsStr::from_bytes(value));
            }
        }
        text(checked(&args, command)?)
    }

    /// A bare repository that reads the dev repository's objects but none of
    /// its configuration, so that settings made in the dev tree (format.to,
    /// diff.* and the like) cannot change exported patches.
    fn format_repo(&self, scratch: &Scratch) -> Result<PathBuf> {
        let dir = scratch.join("format.git");
        if dir.is_dir() {
            return Ok(dir);
        }
        let args = ["init", "-q", "--bare", "--template=", path(&dir)];
        checked(&args, git::command(&self.tmp, &args))?;
        // The scratch directory is in the dev git directory, so a relative
        // alternate reaches its objects whatever characters the path has.
        ensure!(
            scratch.0.parent() == Some(self.git_dir().as_path()),
            "the format repository must be inside the dev git directory"
        );
        let info = dir.join("objects/info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("alternates"), "../../../objects\n")?;
        let shallow = self.git_dir().join("shallow");
        if shallow.is_file() {
            fs::copy(&shallow, dir.join("shallow"))?;
        }
        Ok(dir)
    }

    pub(super) fn format_patch(
        &self,
        scratch: &Scratch,
        sha: &str,
        destination: Option<(&Path, u32)>,
    ) -> Result<Vec<u8>> {
        let repo = self.format_repo(scratch)?;
        let mut args = vec!["--git-dir", path(&repo)];
        args.extend(Self::options(&[
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "format.useAutoBase=false",
            "format-patch",
            "-1",
            "--zero-commit",
            "--no-signature",
            "-N",
            "--no-thread",
            "--no-cover-letter",
        ]));
        let number;
        if let Some((dir, sequence)) = destination {
            number = sequence.to_string();
            args.extend(["--output-directory", path(dir), "--start-number", &number]);
        } else {
            args.push("--stdout");
        }
        args.extend([sha, "--"]);
        checked(&args, git::command(&self.tmp, &args))
    }
}

fn trailers(bytes: &[u8]) -> Vec<(Trailer, String)> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let colon = line.iter().position(|byte| *byte == b':')?;
            let kind = Trailer::from_key(line[..colon].trim_ascii_end())?;
            Some((
                kind,
                String::from_utf8_lossy(line[colon + 1..].trim_ascii()).into_owned(),
            ))
        })
        .collect()
}

pub(super) fn edit_trailer(message: &[u8], kind: Trailer, patch: Option<&str>) -> Result<Vec<u8>> {
    let lines: Vec<_> = message.split_inclusive(|byte| *byte == b'\n').collect();
    let index = lines
        .iter()
        .rposition(|line| {
            line.iter()
                .position(|byte| *byte == b':')
                .is_some_and(|colon| {
                    Trailer::from_key(line[..colon].trim_ascii_end()) == Some(kind)
                })
        })
        .context("cannot find the ownership trailer in git's commit message")?;
    let after = lines[index + 1..]
        .iter()
        .position(|line| !line.starts_with(b" ") && !line.starts_with(b"\t"))
        .map_or(lines.len(), |offset| index + 1 + offset);
    let mut edited = lines[..index].concat();
    if let Some(path) = patch {
        edited.extend_from_slice(format!("Lunar-Patch: {path}\n").as_bytes());
    }
    edited.extend_from_slice(&lines[after..].concat());
    Ok(edited)
}

fn checked(args: &[&str], mut command: Command) -> Result<Vec<u8>> {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().context("cannot run git")?;
    if !status.success() {
        return Err(git::failure(args, status, &stderr));
    }
    Ok(stdout)
}

fn text(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?.trim().to_string())
}

pub(super) fn path(path: &Path) -> &str {
    path.to_str().expect("validated dev path")
}

pub(super) struct Scratch(PathBuf);

impl Scratch {
    pub(super) fn new(parent: &Path) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("lunar-dev-{}-{id}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(anyhow!("cannot create {}: {err}", dir.display())),
            }
        }
    }

    pub(super) fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let file = self.join(name);
        fs::write(&file, bytes).with_context(|| format!("cannot write {}", file.display()))?;
        Ok(file)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
