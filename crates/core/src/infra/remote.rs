// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::config::{Repo, Source, normalize};
use crate::infra::error::FetchError;
use crate::source::manifest::Manifest;

const BODY_LIMIT: u64 = 32 * 1024 * 1024;
const RETRIES: u32 = 4;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GitRef {
    Branch(String),
    Tag(String),
    Commit(String),
}

impl GitRef {
    pub fn from_revision(revision: &str) -> Self {
        if let Some(branch) = revision.strip_prefix("refs/heads/") {
            GitRef::Branch(branch.to_string())
        } else if let Some(tag) = revision.strip_prefix("refs/tags/") {
            GitRef::Tag(tag.to_string())
        } else if revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit()) {
            // lunar.lock writes commits in lower case, as git prints them.
            GitRef::Commit(revision.to_ascii_lowercase())
        } else {
            GitRef::Branch(revision.to_string())
        }
    }

    pub fn spec(&self) -> String {
        match self {
            GitRef::Branch(branch) => format!("refs/heads/{branch}"),
            GitRef::Tag(tag) => format!("refs/tags/{tag}"),
            GitRef::Commit(sha) => sha.clone(),
        }
    }
}

impl fmt::Display for GitRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spec())
    }
}

pub trait Fetcher: Sync {
    fn fetch(&self, repo: &str, reference: &GitRef, path: &str) -> Result<String, FetchError>;
    fn tags(&self, repo: &str, pattern: &str) -> Result<Vec<String>, FetchError>;
    fn resolve_ref(&self, repo: &str, reference: &GitRef) -> Result<String, FetchError>;
    fn tree_entries(
        &self,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<Vec<TreeEntry>, FetchError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

pub fn gitiles_base(repo: &str) -> Option<String> {
    let repo = repo.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let (host, project) = repo.strip_prefix("https://")?.split_once('/')?;
    host.ends_with(".googlesource.com")
        .then(|| format!("https://{host}/{project}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Plain,
    Base64,
}

pub fn file_url(repo: &str, reference: &GitRef, path: &str) -> Option<(String, Encoding)> {
    let repo = repo.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let (host, project) = repo.strip_prefix("https://")?.split_once('/')?;
    let path = normalize(path);
    let spec = reference.spec();
    if host.ends_with(".googlesource.com") {
        Some((
            format!("https://{host}/{project}/+/{spec}/{path}?format=TEXT"),
            Encoding::Base64,
        ))
    } else if host == "github.com" {
        Some((
            format!("https://raw.githubusercontent.com/{project}/{spec}/{path}"),
            Encoding::Plain,
        ))
    } else {
        None
    }
}

pub struct HttpFetcher {
    agent: ureq::Agent,
    tmpdir: Option<PathBuf>,
}

impl HttpFetcher {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .user_agent(concat!("lunar/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self {
            agent,
            tmpdir: None,
        }
    }

    pub fn with_tmpdir(mut self, tmpdir: impl Into<PathBuf>) -> Self {
        self.tmpdir = Some(tmpdir.into());
        self
    }

    fn git(&self, args: &[&str], repo: &str) -> Result<String, FetchError> {
        let unreachable = |reason: String| FetchError::Unreachable {
            url: repo.to_string(),
            reason,
        };
        let mut command = Command::new("git");
        command.args(args).env("GIT_TERMINAL_PROMPT", "0");
        if let Some(tmpdir) = &self.tmpdir {
            command.env("TMPDIR", tmpdir);
        }
        let output = command
            .output()
            .map_err(|err| unreachable(format!("cannot run git: {err}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(unreachable(format!(
                "git {} failed: {}",
                args.first().copied().unwrap_or(""),
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn get_text(&self, url: &str) -> Result<String, FetchError> {
        let unreachable = |reason: String| FetchError::Unreachable {
            url: url.to_string(),
            reason,
        };
        let mut attempt = 0;
        let mut response = loop {
            let response = self
                .agent
                .get(url)
                .call()
                .map_err(|err| unreachable(err.to_string()))?;
            let code = response.status().as_u16();
            if attempt < RETRIES && (code == 429 || code >= 500) {
                std::thread::sleep(retry_delay(&response, attempt));
                attempt += 1;
                continue;
            }
            match code {
                200 => break response,
                404 => {
                    return Err(FetchError::NotFound {
                        url: url.to_string(),
                    });
                }
                code => return Err(unreachable(format!("HTTP {code}"))),
            }
        };
        response
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_string()
            .map_err(|err| unreachable(err.to_string()))
    }
}

impl Default for HttpFetcher {
    fn default() -> Self {
        Self::new()
    }
}

fn retry_delay<B>(response: &ureq::http::Response<B>, attempt: u32) -> Duration {
    let backoff = Duration::from_secs(2u64.pow(attempt + 1));
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(backoff)
        .min(MAX_RETRY_DELAY)
}

impl Fetcher for HttpFetcher {
    fn fetch(&self, repo: &str, reference: &GitRef, path: &str) -> Result<String, FetchError> {
        let Some((url, encoding)) = file_url(repo, reference, path) else {
            return Err(FetchError::Unreachable {
                url: repo.to_string(),
                reason:
                    "single-file access is only implemented for *.googlesource.com and github.com"
                        .to_string(),
            });
        };
        let unreachable = |reason: String| FetchError::Unreachable {
            url: url.clone(),
            reason,
        };
        let body = self.get_text(&url)?;
        match encoding {
            Encoding::Plain => Ok(body),
            Encoding::Base64 => {
                let compact: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                let bytes = STANDARD
                    .decode(compact)
                    .map_err(|err| unreachable(format!("invalid base64 response: {err}")))?;
                String::from_utf8(bytes).map_err(|_| unreachable("file is not UTF-8".to_string()))
            }
        }
    }

    fn tags(&self, repo: &str, pattern: &str) -> Result<Vec<String>, FetchError> {
        let stdout = self.git(&["ls-remote", "--tags", repo, pattern], repo)?;
        Ok(parse_ls_remote_tags(&stdout))
    }

    fn resolve_ref(&self, repo: &str, reference: &GitRef) -> Result<String, FetchError> {
        if let GitRef::Commit(sha) = reference {
            return Ok(sha.clone());
        }
        let spec = reference.spec();
        let peeled = format!("{spec}^{{}}");
        let stdout = self.git(&["ls-remote", repo, &spec, &peeled], repo)?;
        parse_ls_remote_ref(&stdout, &spec).ok_or_else(|| FetchError::NotFound {
            url: format!("{repo} {spec}"),
        })
    }

    fn tree_entries(
        &self,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<Vec<TreeEntry>, FetchError> {
        let Some(base) = gitiles_base(repo) else {
            return Err(FetchError::Unreachable {
                url: repo.to_string(),
                reason: "directory listing is only implemented for *.googlesource.com".to_string(),
            });
        };
        let path = normalize(path);
        let path = if path == "." { String::new() } else { path };
        let url = format!("{base}/+/{commit}/{path}?format=JSON");
        let body = self.get_text(&url)?;
        parse_gitiles_tree(&body).map_err(|reason| FetchError::Unreachable { url, reason })
    }
}

pub fn parse_gitiles_tree(body: &str) -> Result<Vec<TreeEntry>, String> {
    #[derive(Deserialize)]
    struct Listing {
        entries: Option<Vec<TreeEntry>>,
    }
    let json = body.strip_prefix(")]}'").unwrap_or(body);
    let listing: Listing =
        serde_json::from_str(json).map_err(|err| format!("invalid gitiles response: {err}"))?;
    listing
        .entries
        .ok_or_else(|| "path is not a directory".to_string())
}

pub fn parse_ls_remote_ref(output: &str, spec: &str) -> Option<String> {
    let peeled = format!("{spec}^{{}}");
    let find = |wanted: &str| {
        output.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name.trim() == wanted).then(|| sha.trim().to_string())
        })
    };
    find(&peeled).or_else(|| find(spec))
}

pub fn parse_ls_remote_tags(output: &str) -> Vec<String> {
    let mut tags: Vec<String> = output
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|reference| reference.strip_prefix("refs/tags/"))
        .filter(|tag| !tag.ends_with("^{}"))
        .map(str::to_string)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

#[derive(Debug, Clone, Default)]
pub struct FixtureFetcher {
    dirs: Vec<DirFixture>,
    files: Vec<FileFixture>,
    tags: BTreeMap<String, Vec<String>>,
    refs: BTreeMap<(String, String), String>,
    trees: BTreeMap<(String, String), Vec<TreeEntry>>,
}

#[derive(Debug, Clone)]
struct DirFixture {
    repo: String,
    reference: Option<GitRef>,
    dir: PathBuf,
}

#[derive(Debug, Clone)]
struct FileFixture {
    repo: String,
    reference: Option<GitRef>,
    path: String,
    file: PathBuf,
}

impl FixtureFetcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dir(
        mut self,
        repo: impl Into<String>,
        reference: Option<GitRef>,
        dir: impl Into<PathBuf>,
    ) -> Self {
        self.dirs.push(DirFixture {
            repo: repo.into(),
            reference,
            dir: dir.into(),
        });
        self
    }

    pub fn file(
        mut self,
        repo: impl Into<String>,
        reference: Option<GitRef>,
        path: impl Into<String>,
        file: impl Into<PathBuf>,
    ) -> Self {
        self.files.push(FileFixture {
            repo: repo.into(),
            reference,
            path: path.into(),
            file: file.into(),
        });
        self
    }

    pub fn with_tags(mut self, repo: impl Into<String>, tags: Vec<String>) -> Self {
        self.tags.insert(repo.into(), tags);
        self
    }

    pub fn with_ref(
        mut self,
        repo: impl Into<String>,
        reference: &GitRef,
        commit: impl Into<String>,
    ) -> Self {
        self.refs
            .insert((repo.into(), reference.spec()), commit.into());
        self
    }

    pub fn with_tree(
        mut self,
        repo: impl Into<String>,
        path: impl Into<String>,
        entries: Vec<TreeEntry>,
    ) -> Self {
        self.trees
            .insert((repo.into(), normalize(&path.into())), entries);
        self
    }

    /// Fixture layout: `<root>/<source-id>/<path relative to kernel_dir>` for kernel
    /// files and `<root>/manifests/<file>` for manifests (ACK toolchain manifests are
    /// stored as `<manifest branch>.xml`).
    pub fn for_sources<'a>(root: &Path, sources: impl IntoIterator<Item = &'a Source>) -> Self {
        let mut fetcher = Self::new();
        for source in sources {
            let kernel_dir = root.join(&source.id);
            match &source.repo {
                Repo::Git { url, branch, .. } => {
                    fetcher = fetcher.dir(url, Some(GitRef::Branch(branch.clone())), kernel_dir);
                }
                Repo::Manifest {
                    url,
                    branch,
                    file,
                    kernel_project,
                    ..
                } => {
                    let manifest_file = root.join("manifests").join(file);
                    let kernel_url = fs::read_to_string(&manifest_file)
                        .ok()
                        .and_then(|text| Manifest::parse(&text).ok())
                        .and_then(|manifest| {
                            let project = manifest.project(kernel_project)?;
                            manifest.url_for(project, url)
                        });
                    fetcher = fetcher.file(
                        url,
                        Some(GitRef::Branch(branch.clone())),
                        file,
                        manifest_file,
                    );
                    if let Some(kernel_url) = kernel_url {
                        fetcher = fetcher.dir(kernel_url, None, kernel_dir);
                    }
                }
                Repo::Repos { projects, .. } => {
                    for project in projects {
                        if normalize(&project.path) == normalize(&source.layout.kernel_dir) {
                            fetcher = fetcher.dir(&project.url, None, kernel_dir.clone());
                        }
                    }
                }
            }
            if let Some(manifest) = &source.toolchain.manifest {
                fetcher = fetcher.file(
                    &manifest.url,
                    Some(GitRef::Branch(manifest.branch.clone())),
                    "default.xml",
                    root.join("manifests")
                        .join(format!("{}.xml", manifest.branch)),
                );
            }
        }
        fetcher
    }
}

impl Fetcher for FixtureFetcher {
    fn fetch(&self, repo: &str, reference: &GitRef, path: &str) -> Result<String, FetchError> {
        let url = format!("fixture:{repo}/{reference}/{path}");
        let matches = |r: &Option<GitRef>| r.as_ref().is_none_or(|r| r == reference);
        let read = |file: &Path| {
            fs::read_to_string(file).map_err(|err| FetchError::Unreachable {
                url: url.clone(),
                reason: format!("{}: {err}", file.display()),
            })
        };
        let path = normalize(path);
        let mut known = false;
        for fixture in self
            .files
            .iter()
            .filter(|f| f.repo == repo && matches(&f.reference))
        {
            known = true;
            if normalize(&fixture.path) == path {
                return read(&fixture.file);
            }
        }
        for fixture in self
            .dirs
            .iter()
            .filter(|d| d.repo == repo && matches(&d.reference))
        {
            known = true;
            let candidate = fixture.dir.join(&path);
            if candidate.is_file() {
                return read(&candidate);
            }
        }
        if known {
            Err(FetchError::NotFound { url })
        } else {
            Err(FetchError::Unreachable {
                url,
                reason: "no fixture for this repository and reference".to_string(),
            })
        }
    }

    fn tags(&self, repo: &str, _pattern: &str) -> Result<Vec<String>, FetchError> {
        self.tags
            .get(repo)
            .cloned()
            .ok_or_else(|| FetchError::Unreachable {
                url: format!("fixture:{repo}"),
                reason: "no tag fixture".to_string(),
            })
    }

    fn resolve_ref(&self, repo: &str, reference: &GitRef) -> Result<String, FetchError> {
        if let GitRef::Commit(sha) = reference {
            return Ok(sha.clone());
        }
        self.refs
            .get(&(repo.to_string(), reference.spec()))
            .cloned()
            .ok_or_else(|| FetchError::NotFound {
                url: format!("fixture:{repo} {reference}"),
            })
    }

    fn tree_entries(
        &self,
        repo: &str,
        _commit: &str,
        path: &str,
    ) -> Result<Vec<TreeEntry>, FetchError> {
        self.trees
            .get(&(repo.to_string(), normalize(path)))
            .cloned()
            .ok_or_else(|| FetchError::NotFound {
                url: format!("fixture:{repo}/{path}"),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitiles_and_github_urls() {
        let (url, encoding) = file_url(
            "https://android.googlesource.com/kernel/common",
            &GitRef::Branch("android14-6.1".into()),
            "build.config.constants",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://android.googlesource.com/kernel/common/+/refs/heads/android14-6.1/build.config.constants?format=TEXT"
        );
        assert_eq!(encoding, Encoding::Base64);

        let (url, encoding) = file_url(
            "https://github.com/OnePlusOSS/kernel_manifest.git",
            &GitRef::from_revision("oneplus/sm8650"),
            "oneplus_12_b.xml",
        )
        .unwrap();
        assert_eq!(
            url,
            "https://raw.githubusercontent.com/OnePlusOSS/kernel_manifest/refs/heads/oneplus/sm8650/oneplus_12_b.xml"
        );
        assert_eq!(encoding, Encoding::Plain);

        let (url, _) = file_url(
            "https://android.googlesource.com/kernel/common",
            &GitRef::Tag("android14-6.1-2025-01_r13".into()),
            "Makefile",
        )
        .unwrap();
        assert!(url.contains("/+/refs/tags/android14-6.1-2025-01_r13/Makefile"));
        assert!(file_url("https://example.com/x", &GitRef::Branch("b".into()), "f").is_none());
    }

    #[test]
    fn ls_remote_ref_prefers_the_peeled_commit() {
        let output = "aaa\trefs/tags/t\nbbb\trefs/tags/t^{}\n";
        assert_eq!(
            parse_ls_remote_ref(output, "refs/tags/t"),
            Some("bbb".to_string())
        );
        let branch = "ccc\trefs/heads/main-kernel-build-2023\n";
        assert_eq!(
            parse_ls_remote_ref(branch, "refs/heads/main-kernel-build-2023"),
            Some("ccc".to_string())
        );
        assert_eq!(parse_ls_remote_ref(branch, "refs/heads/other"), None);
        assert_eq!(parse_ls_remote_ref("", "refs/heads/x"), None);
    }

    #[test]
    fn gitiles_listing_and_base() {
        let body = ")]}'\n{\"id\":\"x\",\"entries\":[{\"mode\":16877,\"type\":\"tree\",\"id\":\"y\",\"name\":\"bin\"},{\"mode\":33188,\"type\":\"blob\",\"id\":\"z\",\"name\":\"README\"}]}";
        let entries = parse_gitiles_tree(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "bin");
        assert_eq!(entries[0].kind, "tree");
        assert!(parse_gitiles_tree(")]}'\n{\"id\":\"x\"}").is_err());
        assert_eq!(
            gitiles_base("https://android.googlesource.com/kernel/common.git/").as_deref(),
            Some("https://android.googlesource.com/kernel/common")
        );
        assert_eq!(gitiles_base("https://github.com/a/b"), None);
    }

    #[test]
    fn git_refs_from_revisions() {
        assert_eq!(
            GitRef::from_revision("d153b7ab4a4956198957e258d4f370e875c53059"),
            GitRef::Commit("d153b7ab4a4956198957e258d4f370e875c53059".into())
        );
        // A commit in upper case resolves to the lower-case form lunar.lock
        // validates.
        assert_eq!(
            GitRef::from_revision("D153B7AB4A4956198957E258D4F370E875C53059"),
            GitRef::Commit("d153b7ab4a4956198957e258d4f370e875c53059".into())
        );
        assert_eq!(
            GitRef::from_revision("refs/tags/v1"),
            GitRef::Tag("v1".into())
        );
        assert_eq!(
            GitRef::from_revision("oneplus/sm8650_b_16.0.0_oneplus12"),
            GitRef::Branch("oneplus/sm8650_b_16.0.0_oneplus12".into())
        );
    }

    #[test]
    fn ls_remote_output() {
        let output = "aaa\trefs/tags/android14-6.1-2025-01_r1\nbbb\trefs/tags/android14-6.1-2025-01_r1^{}\nccc\trefs/tags/android14-6.1-2024-12_r2\n";
        assert_eq!(
            parse_ls_remote_tags(output),
            vec![
                "android14-6.1-2024-12_r2".to_string(),
                "android14-6.1-2025-01_r1".to_string()
            ]
        );
    }
}
