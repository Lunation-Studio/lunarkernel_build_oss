// SPDX-License-Identifier: Apache-2.0
pub mod device;
pub(crate) mod extends;
pub mod features;
pub mod init;
pub mod lock;
pub mod module_groups;
mod profile;
mod project;
mod source;
mod staging;
pub mod template_diff;
mod toolchain;
pub mod trust;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::infra::error::{ConfigError, location};
use crate::tool::project_template;

pub use extends::{MAX_CHAIN, PROFILES_DIR};
pub use profile::{
    Ak3Image, Ak3Package, FeatureMode, FeatureRef, Package, Profile, ProfileRelease, UnameMode,
};
pub use project::{
    Ak3, BRANCH_PLACEHOLDER, Ccache, ChannelSpec, ConfigValue, Container, DeviceData, Engine,
    External, General, IndexEntry, Jobs, LUNAR_VENDOR, Plugins, Policy, ProjectConfig, Qemu,
    Release, ReleaseLine, Runner, StorageDriver, ToolConfig, VendorEntry, config_values,
    default_channels, https_problem, in_ci, is_external_id, is_external_path, vendor_ref_problem,
};
pub use source::{
    Build, ClangSpec, ConstantsFile, ConstantsFormat, Expect, Generation, Kmi, Layout, ManifestRef,
    Repo, RepoKind, RepoProject, RustSpec, Source, SourceToolchain, Symlinks, is_clang_version,
};
pub use toolchain::{Component, Toolchains};

pub(crate) use source::{normalize, path_contains};

pub const PROJECT_FILE: &str = "lunar.toml";
/// A project's toolchain component locations; every project has one
/// (`lunar init` writes it from [`project_template::TOOLCHAINS`]).
pub const TOOLCHAINS_FILE: &str = "toolchains.toml";
/// The directory of a project's source descriptions, one `<id>.toml` each.
pub const SOURCES_DIR: &str = "sources";

/// The file of source `id` in a project: `sources/<id>.toml`.
pub fn source_file(id: &str) -> String {
    format!("{SOURCES_DIR}/{id}.toml")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    Gki,
    Ogki,
}

impl Flavor {
    pub fn as_str(self) -> &'static str {
        match self {
            Flavor::Gki => "gki",
            Flavor::Ogki => "ogki",
        }
    }
}

impl fmt::Display for Flavor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Flavor {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gki" => Ok(Flavor::Gki),
            "ogki" => Ok(Flavor::Ogki),
            other => Err(format!("unknown flavor {other:?} (expected gki or ogki)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub config: ProjectConfig,
    /// `toolchains.toml`.
    pub toolchains: Toolchains,
    /// The project's `sources/*.toml`, by id ([`source_file`]).
    pub sources: BTreeMap<String, Source>,
    pub profiles: BTreeMap<String, Profile>,
    /// The board descriptions under `boards/`; empty when the directory
    /// does not exist.
    pub devices: device::Devices,
}

impl Project {
    pub fn discover(start: &Path) -> Result<PathBuf, ConfigError> {
        let start = std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf());
        match start
            .ancestors()
            .find(|dir| dir.join(PROJECT_FILE).is_file())
        {
            Some(root) => Ok(root.to_path_buf()),
            None => Err(not_found(&start)),
        }
    }

    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        Self::load_tolerating(root, false)
    }

    /// [`Project::load`] that lets one validation problem pass: a
    /// lunar.toml without the `lunar` vendor entry, which `lunar vendor
    /// add lunar` writes. Every other problem is reported as by
    /// [`Project::load`]; the project's `lunar_vendor()` must not be asked
    /// for while the entry is missing.
    pub fn load_without_lunar_vendor(root: &Path) -> Result<Self, ConfigError> {
        Self::load_tolerating(root, true)
    }

    fn load_tolerating(root: &Path, lunar_vendor_missing: bool) -> Result<Self, ConfigError> {
        if let Some(err) = fs::read_to_string(root.join(PROJECT_FILE))
            .ok()
            .and_then(|text| project::legacy_vendor_table(&text))
        {
            return Err(err);
        }
        if let Some(err) = device::legacy_layout(root) {
            return Err(err);
        }
        let mut problems = Vec::new();
        let mut board = Vec::new();
        let tolerated = |problems: &mut Vec<String>| {
            if lunar_vendor_missing {
                let missing = format!("{PROJECT_FILE}: {}:", project::VENDOR_MISSING);
                problems.retain(|problem| !problem.starts_with(&missing));
            }
        };
        let config: Option<ProjectConfig> = read_toml(root, PROJECT_FILE, &mut problems);
        // Only a toolchains.toml that is not there at all is missing; one
        // that cannot be read is reported as it is. lunar.toml's own errors
        // come first.
        if is_absent(&root.join(TOOLCHAINS_FILE)) {
            if let Some(config) = &config {
                config.validate(&mut Problems::new(&mut problems, PROJECT_FILE));
            }
            tolerated(&mut problems);
            return Err(if problems.is_empty() {
                toolchains_missing(root)
            } else {
                invalid(problems)
            });
        }
        let toolchains: Option<Toolchains> = read_toml(root, TOOLCHAINS_FILE, &mut problems);
        let sources: BTreeMap<String, Source> =
            read_dir::<Source>(root, SOURCES_DIR, false, &mut problems)
                .into_iter()
                .collect();
        let mut profiles = extends::load(root, &mut problems);
        for (name, profile) in &mut profiles {
            profile.source = extends::resolve_source(name, profile.parts(), &sources)?.to_owned();
        }
        let mut devices = device::load(root, &mut problems, &mut board);

        if let Some(config) = &config {
            let p = &mut Problems::new(&mut problems, PROJECT_FILE);
            config.validate(p);
            let branches: BTreeSet<&str> = sources
                .values()
                .map(|source| source.kmi.branch.as_str())
                .collect();
            for vendor in config.branch_vendors() {
                for branch in &branches {
                    if let Some(reference) = vendor.ref_for(branch)
                        && !project::is_branch_ref(&reference)
                    {
                        p.push(format!(
                            "vendor {}: ref expands to {reference:?} for {branch}, which is not a valid Git branch ref",
                            vendor.id
                        ));
                    }
                }
            }
            match source_groups(root, config) {
                Ok(groups) => devices.source_groups = groups,
                Err(why) => devices.source_groups_unknown = Some(why),
            }
        }
        if let Some(toolchains) = &toolchains {
            toolchains.validate(&mut Problems::new(&mut problems, TOOLCHAINS_FILE));
        }
        for (stem, source) in &sources {
            source.validate(
                stem,
                toolchains.as_ref(),
                &mut Problems::new(&mut problems, &source_file(stem)),
            );
        }
        let missing = missing_sources(root, &profiles, &devices);
        devices.validate(&sources, &mut problems, &mut board);
        for (name, profile) in &profiles {
            let file = profile.file();
            let p = &mut Problems::new(&mut problems, &file);
            profile.validate(name, &sources, p);
            devices.validate_profile(profile, p, &mut Problems::new(&mut board, &file));
        }
        tolerated(&mut problems);
        // A board problem makes the whole load an E-BOARD error.
        let board_failed = !board.is_empty();
        problems.extend(board);

        match (config, toolchains) {
            (Some(config), Some(toolchains)) if problems.is_empty() => Ok(Self {
                root: root.to_path_buf(),
                config,
                toolchains,
                sources,
                profiles,
                devices,
            }),
            _ if !missing.is_empty() => Err(at_first_location(
                source_missing(ConfigError::many(problems.clone()), &missing),
                &problems,
            )),
            _ if board_failed => Err(at_first_location(
                ConfigError::many(problems.clone())
                    .with_code(device::E_BOARD)
                    .with_hint(device::BOARD_HINT)
                    .with_next("lunar device list"),
                &problems,
            )),
            _ => Err(invalid(problems)),
        }
    }

    pub fn source(&self, id: &str) -> Result<&Source, ConfigError> {
        self.sources.get(id).ok_or_else(|| {
            if project_template::source(id).is_some() {
                let missing = BTreeSet::from([id.to_string()]);
                return source_missing(
                    ConfigError::new(format!(
                        "source {id:?} has no {} in the project",
                        source_file(id)
                    )),
                    &missing,
                );
            }
            ConfigError::new(format!(
                "unknown source {id:?} (known: {})",
                crate::infra::report::known_names(self.sources.keys())
            ))
            .with_code("source.unknown")
            .with_hint("choose a source id from the configured sources")
            .with_next("lunar sources list")
        })
    }

    pub fn profile(&self, name: &str) -> Result<&Profile, ConfigError> {
        self.profiles.get(name).ok_or_else(|| {
            ConfigError::new(format!(
                "unknown profile {name:?} (known: {})",
                crate::infra::report::known_names(self.profiles.keys())
            ))
            .with_code("profile.unknown")
            .with_hint("choose a profile from the project's profiles directory")
            .with_next("lunar profile list")
        })
    }

    /// The profile a build of `name` uses, with the merged device layers
    /// when the profile names a `device` (see [`device::effective_profile`]).
    /// `ids` resolves feature names to IDs for the merge, normally the
    /// vendor index's [`VendorIndex::ids_of`](crate::build::index::VendorIndex::ids_of).
    pub fn effective_profile(
        &self,
        name: &str,
        ids: &device::FeatureIds<'_>,
    ) -> Result<(Profile, Option<device::ResolvedDevice>), ConfigError> {
        let profile = self.profile(name)?;
        device::effective_profile(
            &self.devices,
            profile,
            &|entry| self.read_config_file(entry),
            ids,
        )
    }

    /// The text of a profile `config` entry that names a fragment file
    /// relative to the project root; `None` when it is not such a file.
    pub fn read_config_file(&self, entry: &str) -> Option<String> {
        is_relative_path(entry)
            .then(|| fs::read_to_string(self.root.join(entry)).ok())
            .flatten()
    }

    pub fn releases_dir(&self, line: Flavor) -> PathBuf {
        self.root.join("releases").join(line.as_str())
    }
}

/// The error for `start`, in which no project file was found: a checkout
/// of the build repository is the tool, not a project.
fn not_found(start: &Path) -> ConfigError {
    let message = format!(
        "no {PROJECT_FILE} found in {} or any parent directory",
        start.display()
    );
    match start.ancestors().find(|dir| is_tool_checkout(dir)) {
        Some(tool) => ConfigError::new(format!(
            "{message}; {} is the lunar tool repository, not a project",
            tool.display()
        ))
        .with_code("project.not_found")
        .with_hint(
            "the build repository is only the tool: run lunar in the configuration repository, or pass --project with its path",
        )
        .with_next("lunar --project <configuration repository> doctor"),
        None => ConfigError::new(message)
            .with_code("project.not_found")
            .with_hint(
                "run lunar in a project directory, pass --project with its path, or start a project with `lunar init`",
            )
            .with_next("lunar init"),
    }
}

/// `config.invalid` for `problems`, at the first TOML syntax error.
fn invalid(problems: Vec<String>) -> ConfigError {
    let err = ConfigError::many(problems.clone())
        .with_code("config.invalid")
        .with_hint("fix the configuration files reported in the message and retry")
        .with_next("lunar sources list");
    at_first_location(err, &problems)
}

/// `err` at the first TOML syntax error among `problems`, if any.
fn at_first_location(err: ConfigError, problems: &[String]) -> ConfigError {
    match toml_location(problems) {
        Some(at) => err.with_at(at),
        None => err,
    }
}

/// The module groups `lunar.lock` records, or why they are not known. The
/// lock is read leniently: loading the project does not fail on it, and a
/// merge that needs a group fails with the reason instead.
fn source_groups(
    root: &Path,
    config: &ProjectConfig,
) -> Result<module_groups::SourceGroups, String> {
    if is_absent(&lock::Lock::path(root)) {
        return Err(format!("{} does not exist", lock::LOCK_FILE));
    }
    let lock = lock::Lock::load(root).map_err(|err| {
        let first = err.problems.first().map_or("", String::as_str);
        let first = first
            .strip_prefix(&format!("{}: ", lock::LOCK_FILE))
            .unwrap_or(first);
        format!("{} did not load: {first}", lock::LOCK_FILE)
    })?;
    Ok(module_groups::source_groups(&lock, config))
}

/// Whether nothing is at `path`, not even a link.
pub(crate) fn is_absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// `config.link`: `file`, relative to the project root, is a symbolic link,
/// which `command` does not write through; it is run again once the link is
/// replaced.
pub(crate) fn link_refused(file: &str, command: &str) -> ConfigError {
    ConfigError::new(format!(
        "{file} is a symbolic link; {command} does not write through links"
    ))
    .with_code("config.link")
    .with_at(file)
    .with_hint(
        "replace the link with the file or directory it points to, or make the change by hand",
    )
    .with_next(command)
}

/// The error for a project at `root` without `toolchains.toml`.
fn toolchains_missing(root: &Path) -> ConfigError {
    ConfigError::new(format!(
        "{} has no {TOOLCHAINS_FILE}: a project lists the download locations of the toolchain components itself",
        root.display()
    ))
    .with_code("config.toolchains_missing")
    .with_at(TOOLCHAINS_FILE)
    .with_hint(
        "write it with `lunar init`, which adds the files of a new project that are missing and leaves the others alone",
    )
    .with_next("lunar init")
}

/// The source ids that a profile or a board names but the project has no
/// `sources/<id>.toml` for: nothing is at that path. A file there that does
/// not load is reported as it is, not as missing.
fn missing_sources(
    root: &Path,
    profiles: &BTreeMap<String, Profile>,
    devices: &device::Devices,
) -> BTreeSet<String> {
    let profile_sources = profiles.values().map(|profile| profile.source.as_str());
    let board_sources = devices.devices.values().flat_map(|device| {
        device
            .kernel
            .iter()
            .map(|(branch, data)| data.source(branch))
    });
    profile_sources
        .chain(board_sources)
        .filter(|id| !id.is_empty() && is_absent(&root.join(source_file(id))))
        .map(str::to_string)
        .collect()
}

/// `err` as `config.source_missing` for the source ids `missing`: the
/// ones lunar has a template of are added with `lunar init --source`.
fn source_missing(err: ConfigError, missing: &BTreeSet<String>) -> ConfigError {
    let (templated, own): (Vec<&String>, Vec<&String>) = missing
        .iter()
        .partition(|id| project_template::source(id).is_some());
    let first = missing
        .iter()
        .next()
        .map(String::as_str)
        .unwrap_or_default();
    let err = err
        .with_code("config.source_missing")
        .with_at(source_file(first));
    if templated.is_empty() {
        return err
            .with_hint(format!(
                "write {} or name a source the project has; lunar has templates for {} only",
                own.iter()
                    .map(|id| source_file(id))
                    .collect::<Vec<_>>()
                    .join(", "),
                project_template::source_ids()
            ))
            .with_next("lunar sources list");
    }
    let command = templated
        .iter()
        .fold(String::from("lunar init"), |command, id| {
            format!("{command} --source {id}")
        });
    let hint = if own.is_empty() {
        format!(
            "add the source from lunar's template with `{command}`; it writes only files that do not exist"
        )
    } else {
        format!(
            "add the sources lunar has templates of with `{command}` and write {} yourself",
            own.iter()
                .map(|id| source_file(id))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    err.with_hint(hint).with_next(command)
}

/// Whether `dir` is a checkout of the build repository, the lunar tool
/// itself: the CLI crate and the templates lunar compiles in.
fn is_tool_checkout(dir: &Path) -> bool {
    dir.join("crates/cli/Cargo.toml").is_file() && dir.join("templates").is_dir()
}

pub(crate) struct Problems<'a> {
    list: &'a mut Vec<String>,
    file: String,
}

impl<'a> Problems<'a> {
    pub(crate) fn new(list: &'a mut Vec<String>, file: &str) -> Self {
        Self {
            list,
            file: file.to_string(),
        }
    }

    pub(crate) fn push(&mut self, message: impl fmt::Display) {
        self.list.push(format!("{}: {message}", self.file));
    }
}

/// Explain a renamed key rejected by `deny_unknown_fields` in the specified table.
pub(crate) fn renamed_toml_key(
    text: &str,
    error: &toml::de::Error,
    member_array: Option<&str>,
    renames: &[(&str, &str)],
) -> Option<String> {
    if !error.message().starts_with("unknown field ") {
        return None;
    }
    let span = error.span()?;
    let root = toml::de::DeTable::parse(text).ok()?;
    let root = root.get_ref();
    let rejected_key = |table: &toml::de::DeTable<'_>| {
        renames.iter().find(|(old, _)| {
            table
                .get_key_value(*old)
                .is_some_and(|(key, _)| key.span() == span)
        })
    };
    let (old, new) = match member_array {
        None => rejected_key(root),
        Some(array) => root
            .get(array)?
            .get_ref()
            .as_array()?
            .iter()
            .filter_map(|member| member.get_ref().as_table())
            .find_map(rejected_key),
    }?;
    Some(format!("`{old}` was renamed to `{new}`"))
}

fn read_toml<T: DeserializeOwned>(
    root: &Path,
    file: &str,
    problems: &mut Vec<String>,
) -> Option<T> {
    let path = root.join(file);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            problems.push(format!("{file}: cannot read: {err}"));
            return None;
        }
    };
    parse_toml(file, &text, problems)
}

/// `text` of the file labelled `label` in messages.
fn parse_toml<T: DeserializeOwned>(
    label: &str,
    text: &str,
    problems: &mut Vec<String>,
) -> Option<T> {
    match toml::from_str(text) {
        Ok(value) => Some(value),
        Err(err) => {
            problems.push(format!("{label}: {}", err.to_string().trim_end()));
            None
        }
    }
}

/// The `at` of the first TOML syntax error among `problems`: they read
/// `<file>: TOML parse error at line <N>, column <M>` (the message of
/// `toml::de::Error` after the file).
pub(crate) fn toml_location(problems: &[String]) -> Option<String> {
    problems.iter().find_map(|problem| {
        let (file, rest) = problem.split_once(": TOML parse error at line ")?;
        let line = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()?;
        Some(location(file, Some(line), None))
    })
}

/// The 1-based line of a TOML error in `text`.
pub(crate) fn toml_error_line(text: &str, err: &toml::de::Error) -> Option<usize> {
    let start = err.span()?.start.min(text.len());
    Some(
        text.as_bytes()[..start]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1,
    )
}

fn read_dir<T: DeserializeOwned>(
    root: &Path,
    dir: &str,
    required: bool,
    problems: &mut Vec<String>,
) -> BTreeMap<String, T> {
    let mut out = BTreeMap::new();
    let entries = match fs::read_dir(root.join(dir)) {
        Ok(entries) => entries,
        Err(err) => {
            if required || err.kind() != std::io::ErrorKind::NotFound {
                problems.push(format!("{dir}/: cannot read directory: {err}"));
            }
            return out;
        }
    };
    let mut stems: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "toml"))
        .filter_map(|path| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .collect();
    stems.sort();
    for stem in stems {
        if let Some(value) = read_toml(root, &format!("{dir}/{stem}.toml"), problems) {
            out.insert(stem, value);
        }
    }
    out
}

pub(crate) fn is_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !value.starts_with(['-', '.'])
}

/// The most `/`-separated segments a feature ID may have.
pub const MAX_FEATURE_ID_DEPTH: usize = 6;

/// Whether `value` is a feature ID: the feature directory's path relative to
/// the vendor repository root, 1 to [`MAX_FEATURE_ID_DEPTH`] segments of
/// lower-case ASCII letters, digits and `_`, joined by `/`.
pub fn is_feature_id(value: &str) -> bool {
    let segments: Vec<&str> = value.split('/').collect();
    segments.len() <= MAX_FEATURE_ID_DEPTH && segments.iter().all(|s| is_feature_segment(s))
}

/// Whether `value` is one segment of a feature ID or alias (`^[a-z0-9_]+$`).
pub fn is_feature_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

pub(crate) fn is_relative_path(value: &str) -> bool {
    let path = Path::new(value);
    !value.is_empty()
        && path.is_relative()
        && path.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_syntax_errors_are_located_at_their_line() {
        let mut problems = vec!["sources/x.toml: unknown source".to_string()];
        let parsed: Option<toml::Value> = parse_toml(
            "profiles/p.toml",
            "name = \"p\"\nsource = \n",
            &mut problems,
        );
        assert!(parsed.is_none());
        assert_eq!(
            toml_location(&problems).as_deref(),
            Some("profiles/p.toml:2")
        );
        assert_eq!(toml_location(&problems[..1]), None);
        // The line the message of the error names.
        for text in ["a = 1\n\nb = [\n", "a = 1\nb = \n", "a = 1\n[x\n"] {
            let err = toml::from_str::<toml::Value>(text).unwrap_err();
            let line = toml_error_line(text, &err).unwrap();
            assert!(
                err.to_string()
                    .starts_with(&format!("TOML parse error at line {line}, ")),
                "{err}"
            );
        }
    }

    #[test]
    fn the_tool_repository_without_a_project_file_says_so() {
        let root = std::env::temp_dir().join(format!("lunar-tool-checkout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("crates/cli/src")).unwrap();
        fs::create_dir_all(root.join("templates")).unwrap();
        fs::write(root.join("crates/cli/Cargo.toml"), "").unwrap();
        let err = not_found(&root.join("crates/cli/src"));
        assert_eq!(err.details.code, Some("project.not_found"));
        let message = err.to_string();
        assert!(
            message.contains(&format!(
                "{} is the lunar tool repository, not a project",
                root.display()
            )),
            "{message}"
        );
        assert!(
            err.details
                .hint
                .as_deref()
                .unwrap()
                .starts_with("the build repository is only the tool"),
            "{err:?}"
        );
        // A project file still makes it a project (the build repository
        // until its configuration moves out).
        fs::write(root.join(PROJECT_FILE), "").unwrap();
        assert_eq!(Project::discover(&root.join("crates")).unwrap(), root);
        let _ = fs::remove_dir_all(&root);
        // Outside a checkout the error is the plain one.
        let err = not_found(Path::new("/"));
        assert_eq!(err.details.code, Some("project.not_found"));
        assert!(!err.to_string().contains("tool repository"), "{err}");
    }

    #[test]
    fn feature_ids_are_one_to_six_lower_case_segments() {
        for id in [
            "lunar_info",
            "core/info",
            "a/b/c/d/e/f",
            "drivers/block/zram/tiered",
            "x1_2",
        ] {
            assert!(is_feature_id(id), "{id}");
        }
        for id in [
            "",
            "/core",
            "core/",
            "core//info",
            "Core/info",
            "core/in-fo",
            "core/in.fo",
            "a/b/c/d/e/f/g",
            "core\\info",
        ] {
            assert!(!is_feature_id(id), "{id}");
        }
        assert!(is_feature_segment("lunar_demo_fs") && !is_feature_segment("core/info"));
    }
}
