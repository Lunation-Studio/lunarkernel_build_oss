// SPDX-License-Identifier: Apache-2.0
pub mod constants;
pub mod content;
pub mod fetch;
pub mod kconfig;
pub mod manifest;
pub mod system_toolchain;
pub mod toolchain;
pub mod version;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::{
    ClangSpec, Flavor, Generation, Repo, RepoKind, RustSpec, Source, normalize, path_contains,
};
use crate::infra::error::{ConfigError, ErrorExt, FetchError};
use crate::infra::home::Home;
use crate::infra::remote::{Fetcher, GitRef};
use crate::infra::report::{CheckItem, ItemStatus, Status};
use crate::source::manifest::{FileLink, Manifest};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeInfo {
    pub repo: String,
    pub reference: String,
    pub kernel_version: Option<String>,
    pub branch: Option<String>,
    pub kmi_generation: Option<u32>,
    pub clang: Option<String>,
    pub rust: String,
    pub config_rust: bool,
    pub config_gendwarfksyms: bool,
    pub toolchain_manifest_revision: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceCheck {
    pub id: String,
    pub flavor: Flavor,
    pub kind: RepoKind,
    pub tag: Option<String>,
    pub status: Status,
    pub tree: Option<TreeInfo>,
    pub items: Vec<CheckItem>,
    pub error: Option<String>,
    #[serde(skip)]
    pub files: BTreeMap<String, String>,
}

impl SourceCheck {
    pub fn mismatches(&self) -> impl Iterator<Item = &CheckItem> {
        self.items
            .iter()
            .filter(|item| item.status == ItemStatus::Mismatch)
    }

    pub fn save(&self, home: &Home) -> Result<Option<PathBuf>> {
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        let dir = Home::source_cache(&self.id, self.tag.as_deref());
        for (path, text) in &self.files {
            home.write(dir.join("files").join(path), text)?;
        }
        let path = home.write(dir.join("tree.json"), serde_json::to_string_pretty(tree)?)?;
        Ok(Some(path))
    }
}

pub fn load_tree(home: &Home, id: &str, tag: Option<&str>) -> Result<Option<TreeInfo>> {
    let path = Home::source_cache(id, tag).join("tree.json");
    match home.read_to_string(&path)? {
        Some(text) => Ok(Some(serde_json::from_str(&text)?)),
        None => Ok(None),
    }
}

pub fn validate_tag(source: &Source, tag: &str) -> Result<(), ConfigError> {
    match &source.repo {
        Repo::Git { tag_glob, .. } => match tag_glob {
            Some(glob) if !glob_match(glob, tag) => Err(ConfigError::new(format!(
                "tag {tag:?} does not match repo.tag_glob {glob:?} of source {}",
                source.id
            ))
            .with_code("source.tag_invalid")
            .with_hint("choose a release tag matching this source's repo.tag_glob")
            .with_next(format!("lunar sources tags {}", source.id))),
            _ => Ok(()),
        },
        _ => Err(ConfigError::new(format!(
            "--tag is only supported for kind = \"git\" sources; {} is kind = \"{}\"",
            source.id,
            source.repo.kind().as_str()
        ))
        .with_code("cli.argument_invalid")
        .with_hint("omit --tag for this source or choose a git source")
        .with_next(format!("lunar sources show {}", source.id))),
    }
}

pub fn check_sources(
    sources: &[&Source],
    fetcher: &dyn Fetcher,
    tag: Option<&str>,
) -> Vec<SourceCheck> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .iter()
            .map(|source| scope.spawn(move || check_source(source, fetcher, tag)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("source check thread panicked"))
            .collect()
    })
}

pub fn check_source(source: &Source, fetcher: &dyn Fetcher, tag: Option<&str>) -> SourceCheck {
    let mut check = SourceCheck {
        id: source.id.clone(),
        flavor: source.flavor,
        kind: source.repo.kind(),
        tag: tag.map(str::to_string),
        status: Status::Ok,
        tree: None,
        items: Vec::new(),
        error: None,
        files: BTreeMap::new(),
    };
    if let Some(tag) = tag
        && let Err(err) = validate_tag(source, tag)
    {
        check.status = Status::Mismatch;
        check.error = Some(err.to_string());
        return check;
    }
    match run_check(source, fetcher, tag, &mut check) {
        Ok(()) => {
            check.status = if check.mismatches().next().is_some() {
                Status::Mismatch
            } else {
                Status::Ok
            };
        }
        Err(err) => {
            check.status = Status::Unreachable;
            check.error = Some(err.to_string());
            check.tree = None;
        }
    }
    check
}

struct KernelLocation {
    repo: String,
    reference: GitRef,
    subdir: String,
}

impl KernelLocation {
    fn path(&self, path: &str) -> String {
        if self.subdir == "." {
            normalize(path)
        } else {
            normalize(&format!("{}/{path}", self.subdir))
        }
    }
}

fn fetch_optional(
    fetcher: &dyn Fetcher,
    repo: &str,
    reference: &GitRef,
    path: &str,
) -> Result<Option<String>, FetchError> {
    match fetcher.fetch(repo, reference, path) {
        Ok(text) => Ok(Some(text)),
        Err(FetchError::NotFound { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

fn run_check(
    source: &Source,
    fetcher: &dyn Fetcher,
    tag: Option<&str>,
    check: &mut SourceCheck,
) -> Result<(), FetchError> {
    let Some(location) = locate_kernel(source, fetcher, tag, check)? else {
        return Ok(());
    };
    let layout = &source.layout;

    let mut kernel_file = |name: &str, path: &str| -> Result<Option<String>, FetchError> {
        let text = fetch_optional(
            fetcher,
            &location.repo,
            &location.reference,
            &location.path(path),
        )?;
        match &text {
            Some(text) => {
                check
                    .files
                    .insert(format!("kernel/{}", normalize(path)), text.clone());
            }
            None => check.items.push(CheckItem::mismatch(
                name,
                &format!("{path} present"),
                "missing",
            )),
        }
        Ok(text)
    };

    let constants_text = kernel_file("layout.constants", &layout.constants.file)?;
    let kmi_text = match &layout.kmi_generation_file {
        Some(file) => kernel_file("layout.kmi_generation_file", &file.file)?,
        None => None,
    };
    let defconfig = kernel_file("layout.defconfig", &layout.defconfig)?;
    let makefile = kernel_file("Makefile", "Makefile")?;

    let tree_constants = match &constants_text {
        Some(text) => constants::tree_constants(
            &layout.constants,
            text,
            layout.kmi_generation_file.as_ref().zip(kmi_text.as_deref()),
        ),
        None => constants::TreeConstants::default(),
    };
    let defconfig = defconfig.unwrap_or_default();
    let mut tree = TreeInfo {
        repo: location.repo.clone(),
        reference: location.reference.spec(),
        kernel_version: makefile.as_deref().and_then(constants::kernel_version),
        branch: tree_constants.branch,
        kmi_generation: tree_constants.kmi_generation,
        clang: tree_constants.clang,
        rust: tree_constants.rust.unwrap_or_else(|| "none".to_string()),
        config_rust: constants::defconfig_enabled(&defconfig, "CONFIG_RUST"),
        config_gendwarfksyms: constants::defconfig_enabled(&defconfig, "CONFIG_GENDWARFKSYMS"),
        toolchain_manifest_revision: None,
    };

    if let Some(manifest) = &source.toolchain.manifest {
        let reference = GitRef::Branch(manifest.branch.clone());
        let expected = source.toolchain.prebuilts_ref.as_str();
        match fetch_optional(fetcher, &manifest.url, &reference, "default.xml")? {
            None => check.items.push(CheckItem::mismatch(
                "prebuilts_ref",
                expected,
                format!("{} default.xml missing", manifest.branch),
            )),
            Some(text) => {
                match Manifest::parse(&text) {
                    Ok(parsed) => {
                        tree.toolchain_manifest_revision = parsed.default.revision.clone();
                        check.items.push(CheckItem::compare(
                            "prebuilts_ref",
                            expected,
                            parsed.default.revision.as_deref(),
                        ));
                    }
                    Err(err) => check.items.push(CheckItem::mismatch(
                        "prebuilts_ref",
                        expected,
                        err.to_string(),
                    )),
                }
                check
                    .files
                    .insert("toolchain-manifest/default.xml".to_string(), text);
            }
        }
    }

    compare_tree(source, &tree, &mut check.items);
    check.tree = Some(tree);
    Ok(())
}

fn locate_kernel(
    source: &Source,
    fetcher: &dyn Fetcher,
    tag: Option<&str>,
    check: &mut SourceCheck,
) -> Result<Option<KernelLocation>, FetchError> {
    let kernel_dir = normalize(&source.layout.kernel_dir);
    match &source.repo {
        Repo::Git { url, branch, .. } => Ok(Some(KernelLocation {
            repo: url.clone(),
            reference: match tag {
                Some(tag) => GitRef::Tag(tag.to_string()),
                None => GitRef::Branch(branch.clone()),
            },
            subdir: kernel_dir,
        })),
        Repo::Repos { projects, .. } => {
            let project = projects
                .iter()
                .filter(|project| path_contains(&project.path, &kernel_dir))
                .max_by_key(|project| normalize(&project.path).len());
            Ok(project.map(|project| {
                let base = normalize(&project.path);
                let subdir = if base == "." {
                    kernel_dir.clone()
                } else {
                    kernel_dir
                        .strip_prefix(&format!("{base}/"))
                        .unwrap_or(".")
                        .to_string()
                };
                KernelLocation {
                    repo: project.url.clone(),
                    reference: GitRef::from_revision(&project.revision),
                    subdir,
                }
            }))
        }
        Repo::Manifest {
            url,
            branch,
            file,
            kernel_project,
            projects,
            ..
        } => {
            let reference = GitRef::Branch(branch.clone());
            let Some(text) = fetch_optional(fetcher, url, &reference, file)? else {
                check.items.push(CheckItem::mismatch(
                    "repo.file",
                    &format!("{file} present"),
                    "missing",
                ));
                return Ok(None);
            };
            check
                .files
                .insert(format!("manifest/{}", normalize(file)), text.clone());
            let manifest = match Manifest::parse(&text) {
                Ok(manifest) => manifest,
                Err(err) => {
                    check.items.push(CheckItem::mismatch(
                        "repo.file",
                        "valid repo manifest",
                        err.to_string(),
                    ));
                    return Ok(None);
                }
            };
            for name in projects {
                let item = match manifest.project(name) {
                    Some(project) => CheckItem {
                        name: format!("project {name}"),
                        expected: "listed".to_string(),
                        actual: format!(
                            "{} @ {}",
                            project.path,
                            manifest.revision_for(project).unwrap_or("?")
                        ),
                        status: ItemStatus::Ok,
                    },
                    None => CheckItem::mismatch(format!("project {name}"), "listed", "missing"),
                };
                check.items.push(item);
            }
            let Some(kernel) = manifest.project(kernel_project) else {
                return Ok(None);
            };
            check.items.push(CheckItem::compare(
                "kernel_dir",
                &kernel_dir,
                Some(&kernel.path),
            ));
            let Some(revision) = manifest.revision_for(kernel) else {
                check.items.push(CheckItem::mismatch(
                    "kernel revision",
                    "set in manifest",
                    "missing",
                ));
                return Ok(None);
            };
            let Some(repo) = manifest.url_for(kernel, url) else {
                check.items.push(CheckItem::mismatch(
                    "kernel remote",
                    "defined in manifest",
                    "missing",
                ));
                return Ok(None);
            };
            Ok(Some(KernelLocation {
                repo,
                reference: GitRef::from_revision(revision),
                subdir: ".".to_string(),
            }))
        }
    }
}

fn compare_tree(source: &Source, tree: &TreeInfo, items: &mut Vec<CheckItem>) {
    match &tree.branch {
        Some(branch) => items.push(CheckItem::compare(
            "branch",
            &source.kmi.branch,
            Some(branch),
        )),
        None => items.push(CheckItem::info("branch", &source.kmi.branch, None)),
    }

    let generation = tree.kmi_generation.map(|g| g.to_string());
    items.push(match source.kmi.generation {
        Generation::Value(n) => {
            CheckItem::compare("kmi_generation", &n.to_string(), generation.as_deref())
        }
        Generation::Tree => CheckItem::info("kmi_generation", "tree", generation.as_deref()),
    });

    items.push(match &source.toolchain.clang {
        ClangSpec::Version(v) => CheckItem::compare("clang", v, tree.clang.as_deref()),
        ClangSpec::Tree => CheckItem::info("clang", "tree", tree.clang.as_deref()),
    });

    items.push(match &source.toolchain.rust {
        RustSpec::None => CheckItem::compare("rust", "none", Some(&tree.rust)),
        RustSpec::Version(v) => CheckItem::compare("rust", v, Some(&tree.rust)),
        RustSpec::Tree => CheckItem::info("rust", "tree", Some(&tree.rust)),
    });

    let major_minor = tree
        .kernel_version
        .as_deref()
        .map(|version| version.split('.').take(2).collect::<Vec<_>>().join("."));
    items.push(CheckItem::compare(
        "kernel",
        &source.kernel,
        major_minor.as_deref(),
    ));

    let yes_no = |value: bool| if value { "y" } else { "n" };
    for (name, expected, actual) in [
        ("CONFIG_RUST", source.expect.rust, tree.config_rust),
        (
            "CONFIG_GENDWARFKSYMS",
            source.expect.gendwarfksyms,
            tree.config_gendwarfksyms,
        ),
    ] {
        items.push(match expected {
            Some(expected) => CheckItem::compare(name, yes_no(expected), Some(yes_no(actual))),
            None => CheckItem::info(name, "-", Some(yes_no(actual))),
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncStatus {
    UpToDate,
    Outdated,
    NoManifest,
    NotFound,
    Unreachable,
}

impl SyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncStatus::UpToDate => "up-to-date",
            SyncStatus::Outdated => "outdated",
            SyncStatus::NoManifest => "no-manifest",
            SyncStatus::NotFound => "not-found",
            SyncStatus::Unreachable => "unreachable",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub id: String,
    pub manifest_url: Option<String>,
    pub manifest_branch: Option<String>,
    pub configured: String,
    pub default_revision: Option<String>,
    pub suggested_prebuilts_ref: Option<String>,
    pub status: SyncStatus,
    pub error: Option<String>,
}

impl SyncResult {
    pub fn exit_code(results: &[SyncResult]) -> u8 {
        let statuses = results.iter().map(|r| match r.status {
            SyncStatus::NotFound => Status::Mismatch,
            SyncStatus::Unreachable => Status::Unreachable,
            _ => Status::Ok,
        });
        crate::infra::report::overall(statuses).exit_code()
    }
}

pub fn sync_sources(sources: &[&Source], fetcher: &dyn Fetcher) -> Vec<SyncResult> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .iter()
            .map(|source| scope.spawn(move || sync_source(source, fetcher)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("source sync thread panicked"))
            .collect()
    })
}

pub fn sync_source(source: &Source, fetcher: &dyn Fetcher) -> SyncResult {
    let mut result = SyncResult {
        id: source.id.clone(),
        manifest_url: None,
        manifest_branch: None,
        configured: source.toolchain.prebuilts_ref.clone(),
        default_revision: None,
        suggested_prebuilts_ref: None,
        status: SyncStatus::NoManifest,
        error: None,
    };
    let Some(manifest) = &source.toolchain.manifest else {
        return result;
    };
    result.manifest_url = Some(manifest.url.clone());
    result.manifest_branch = Some(manifest.branch.clone());
    let reference = GitRef::Branch(manifest.branch.clone());
    match fetcher.fetch(&manifest.url, &reference, "default.xml") {
        Ok(text) => match Manifest::parse(&text) {
            Ok(parsed) => {
                let revision = parsed.default.revision;
                result.status = if revision.as_deref() == Some(result.configured.as_str()) {
                    SyncStatus::UpToDate
                } else {
                    SyncStatus::Outdated
                };
                if revision.is_none() {
                    result.error = Some("manifest has no <default revision>".to_string());
                }
                result.suggested_prebuilts_ref = revision.clone();
                result.default_revision = revision;
            }
            Err(err) => {
                result.status = SyncStatus::NotFound;
                result.error = Some(err.to_string());
            }
        },
        Err(err @ FetchError::NotFound { .. }) => {
            result.status = SyncStatus::NotFound;
            result.error = Some(err.to_string());
        }
        Err(err) => {
            result.status = SyncStatus::Unreachable;
            result.error = Some(err.to_string());
        }
    }
    result
}

pub fn list_tags(source: &Source, fetcher: &dyn Fetcher) -> Result<Vec<String>> {
    let Repo::Git {
        url,
        tag_glob: Some(glob),
        ..
    } = &source.repo
    else {
        return Err(ConfigError::new(format!(
            "source {} has no tags: only kind = \"git\" sources with repo.tag_glob support tags",
            source.id
        ))
        .with_code("cli.argument_invalid")
        .with_hint("choose a git source with repo.tag_glob to list release tags")
        .with_next("lunar sources list")
        .into());
    };
    let mut tags = fetcher.tags(url, glob).map_err(|err| {
        let details = err
            .details()
            .next(format!("lunar sources tags {}", source.id));
        anyhow::Error::new(err).coded(details)
    })?;
    tags.retain(|tag| glob_match(glob, tag));
    sort_tags(&mut tags);
    tags.dedup();
    Ok(tags)
}

pub fn tag_key(tag: &str) -> Option<(u32, u32, u32)> {
    let (rest, release) = tag.rsplit_once("_r")?;
    let (rest, month) = rest.rsplit_once('-')?;
    let (_, year) = rest.rsplit_once('-')?;
    let number = |value: &str, len: Option<usize>| {
        let ok = !value.is_empty()
            && value.chars().all(|c| c.is_ascii_digit())
            && len.is_none_or(|len| value.len() == len);
        ok.then(|| value.parse::<u32>().ok()).flatten()
    };
    let month_value = number(month, Some(2)).filter(|m| (1..=12).contains(m))?;
    Some((number(year, Some(4))?, month_value, number(release, None)?))
}

pub fn sort_tags(tags: &mut [String]) {
    tags.sort_by(|a, b| match (tag_key(a), tag_key(b)) {
        (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    });
}

pub fn glob_match(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, v));
            p += 1;
        } else if let Some((star_p, star_v)) = star {
            p = star_p + 1;
            v = star_v + 1;
            star = Some((star_p, star_v + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowResult {
    pub source: Source,
    pub projects: Vec<SelectedProject>,
    pub manifest_status: Status,
    pub manifest_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SelectedProject {
    pub name: String,
    pub found: bool,
    pub kernel: bool,
    pub path: Option<String>,
    pub revision: Option<String>,
    pub url: Option<String>,
    pub linkfiles: Vec<FileLink>,
}

pub fn show_source(source: &Source, fetcher: &dyn Fetcher) -> ShowResult {
    let mut result = ShowResult {
        source: source.clone(),
        projects: Vec::new(),
        manifest_status: Status::Ok,
        manifest_error: None,
    };
    let kernel_dir = normalize(&source.layout.kernel_dir);
    match &source.repo {
        Repo::Git { url, branch, .. } => result.projects.push(SelectedProject {
            name: url.rsplit('/').next().unwrap_or(url).to_string(),
            found: true,
            kernel: true,
            path: Some(kernel_dir),
            revision: Some(GitRef::Branch(branch.clone()).spec()),
            url: Some(url.clone()),
            linkfiles: Vec::new(),
        }),
        Repo::Repos { projects, .. } => {
            for project in projects {
                let path = normalize(&project.path);
                result.projects.push(SelectedProject {
                    name: project
                        .url
                        .rsplit('/')
                        .next()
                        .unwrap_or(&project.url)
                        .to_string(),
                    found: true,
                    kernel: path_contains(&path, &kernel_dir),
                    path: Some(path),
                    revision: Some(project.revision.clone()),
                    url: Some(project.url.clone()),
                    linkfiles: Vec::new(),
                });
            }
        }
        Repo::Manifest {
            url,
            branch,
            file,
            kernel_project,
            projects,
            ..
        } => {
            let manifest = fetcher
                .fetch(url, &GitRef::Branch(branch.clone()), file)
                .map_err(|err| {
                    let status = match err {
                        FetchError::NotFound { .. } => Status::Mismatch,
                        FetchError::Unreachable { .. } => Status::Unreachable,
                    };
                    (status, err.to_string())
                })
                .and_then(|text| {
                    Manifest::parse(&text).map_err(|err| (Status::Mismatch, err.to_string()))
                });
            match manifest {
                Ok(manifest) => {
                    for name in projects {
                        let project = manifest.project(name);
                        result.projects.push(SelectedProject {
                            name: name.clone(),
                            found: project.is_some(),
                            kernel: name == kernel_project,
                            path: project.map(|p| p.path.clone()),
                            revision: project
                                .and_then(|p| manifest.revision_for(p))
                                .map(str::to_string),
                            url: project.and_then(|p| manifest.url_for(p, url)),
                            linkfiles: project.map(|p| p.linkfiles.clone()).unwrap_or_default(),
                        });
                    }
                    if result.projects.iter().any(|p| !p.found) {
                        result.manifest_status = Status::Mismatch;
                        result.manifest_error =
                            Some("some repo.projects are missing from the manifest".to_string());
                    }
                }
                Err((status, error)) => {
                    result.manifest_status = status;
                    result.manifest_error = Some(error);
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_ordering() {
        let mut tags: Vec<String> = [
            "android14-6.1-2025-01_r10",
            "android14-6.1-lts",
            "android14-6.1-2024-12_r2",
            "android14-6.1-2025-01_r9",
            "android14-6.1-2025-01_r1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        sort_tags(&mut tags);
        assert_eq!(
            tags,
            vec![
                "android14-6.1-2024-12_r2",
                "android14-6.1-2025-01_r1",
                "android14-6.1-2025-01_r9",
                "android14-6.1-2025-01_r10",
                "android14-6.1-lts",
            ]
        );
        assert_eq!(tag_key("android12-5.10-2026-07_r2"), Some((2026, 7, 2)));
        assert_eq!(tag_key("android12-5.10-2026-13_r2"), None);
    }

    #[test]
    fn globs() {
        assert!(glob_match("android14-6.1-*", "android14-6.1-2025-01_r13"));
        assert!(!glob_match("android14-6.1-*", "android15-6.6-2025-01_r1"));
        assert!(glob_match("a*b?d", "axxbcd"));
        assert!(!glob_match("a*b?d", "axxbd"));
    }
}
