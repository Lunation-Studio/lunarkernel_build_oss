// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fmt;

use anyhow::Context as _;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{Flavor, Problems, Toolchains, is_identifier, is_relative_path};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub id: String,
    pub flavor: Flavor,
    pub kernel: String,
    pub arch: String,
    pub repo: Repo,
    pub layout: Layout,
    pub kmi: Kmi,
    pub toolchain: SourceToolchain,
    #[serde(default)]
    pub expect: Expect,
    pub build: Build,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Repo {
    Git {
        url: String,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag_glob: Option<String>,
    },
    Manifest {
        url: String,
        branch: String,
        file: String,
        kernel_project: String,
        projects: Vec<String>,
        #[serde(default)]
        symlinks: Symlinks,
    },
    Repos {
        #[serde(default)]
        symlinks: Symlinks,
        projects: Vec<RepoProject>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoKind {
    Git,
    Manifest,
    Repos,
}

impl RepoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RepoKind::Git => "git",
            RepoKind::Manifest => "manifest",
            RepoKind::Repos => "repos",
        }
    }
}

impl Repo {
    pub fn kind(&self) -> RepoKind {
        match self {
            Repo::Git { .. } => RepoKind::Git,
            Repo::Manifest { .. } => RepoKind::Manifest,
            Repo::Repos { .. } => RepoKind::Repos,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoProject {
    pub url: String,
    pub revision: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Symlinks {
    #[default]
    Resolve,
    Prune,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    #[serde(default = "default_kernel_dir")]
    pub kernel_dir: String,
    pub constants: ConstantsFile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kmi_generation_file: Option<ConstantsFile>,
    pub defconfig: String,
    #[serde(default)]
    pub protected_exports: Vec<String>,
}

fn default_kernel_dir() -> String {
    ".".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstantsFile {
    pub file: String,
    pub format: ConstantsFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clang_from: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConstantsFormat {
    Shell,
    Starlark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kmi {
    pub branch: String,
    pub generation: Generation,
    #[serde(default = "default_stg")]
    pub stg: String,
    #[serde(default)]
    pub symbol_lists: Vec<String>,
}

pub const DEFAULT_STG: &str = "android/abi_gki_aarch64.stg";

fn default_signing_key() -> String {
    "module_signing".to_string()
}

fn default_stg() -> String {
    DEFAULT_STG.to_string()
}

impl Kmi {
    pub fn android_release(&self) -> Option<&str> {
        let (prefix, _) = self.branch.split_once('-')?;
        let digits = prefix.strip_prefix("android")?;
        (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then_some(prefix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    Tree,
    Value(u32),
}

impl Serialize for Generation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Generation::Tree => serializer.serialize_str("tree"),
            Generation::Value(n) => serializer.serialize_u32(*n),
        }
    }
}

impl<'de> Deserialize<'de> for Generation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GenerationVisitor;

        impl Visitor<'_> for GenerationVisitor {
            type Value = Generation;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative integer or \"tree\"")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Generation, E> {
                u32::try_from(v)
                    .map(Generation::Value)
                    .map_err(|_| E::custom(format!("invalid KMI generation {v}")))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Generation, E> {
                u32::try_from(v)
                    .map(Generation::Value)
                    .map_err(|_| E::custom(format!("invalid KMI generation {v}")))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Generation, E> {
                if v == "tree" {
                    Ok(Generation::Tree)
                } else {
                    Err(E::custom(format!(
                        "expected an integer or \"tree\", found {v:?}"
                    )))
                }
            }
        }

        deserializer.deserialize_any(GenerationVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ClangSpec {
    Tree,
    Version(String),
}

impl TryFrom<String> for ClangSpec {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "tree" {
            Ok(ClangSpec::Tree)
        } else if is_clang_version(&value) {
            Ok(ClangSpec::Version(value))
        } else {
            Err(format!(
                "invalid clang version {value:?} (expected \"tree\" or a version like \"r487747c\")"
            ))
        }
    }
}

impl From<ClangSpec> for String {
    fn from(value: ClangSpec) -> Self {
        match value {
            ClangSpec::Tree => "tree".to_string(),
            ClangSpec::Version(v) => v,
        }
    }
}

pub fn is_clang_version(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('r') else {
        return false;
    };
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && rest[digits..].chars().all(|c| c.is_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum RustSpec {
    None,
    Tree,
    Version(String),
}

impl TryFrom<String> for RustSpec {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "none" => Ok(RustSpec::None),
            "tree" => Ok(RustSpec::Tree),
            "" => Err("rust must be \"none\", \"tree\" or a version".to_string()),
            _ if value.chars().any(char::is_whitespace) => {
                Err(format!("invalid rust version {value:?}"))
            }
            _ => Ok(RustSpec::Version(value)),
        }
    }
}

impl From<RustSpec> for String {
    fn from(value: RustSpec) -> Self {
        match value {
            RustSpec::None => "none".to_string(),
            RustSpec::Tree => "tree".to_string(),
            RustSpec::Version(v) => v,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceToolchain {
    pub clang: ClangSpec,
    pub rust: RustSpec,
    pub prebuilts_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ManifestRef>,
    pub components: Vec<String>,
    /// Per-source overrides of `component.<name>.subdir` in toolchains.toml,
    /// for prebuilts branches whose layout differs (`{version}` is expanded).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subdirs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestRef {
    pub url: String,
    pub branch: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gendwarfksyms: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    #[serde(default)]
    pub make_vars: BTreeMap<String, String>,
    #[serde(default = "default_signing_key")]
    pub signing_key: String,
    pub targets: Vec<String>,
    pub image: String,
}

impl Source {
    pub fn to_toml(&self) -> anyhow::Result<String> {
        let text = toml::to_string(self).context("cannot render the source description")?;
        lunar_style::fix(&text).context("cannot lay out the source description")
    }

    pub(crate) fn validate(&self, stem: &str, toolchains: Option<&Toolchains>, p: &mut Problems) {
        if self.id != stem {
            p.push(format!(
                "id {:?} must equal the file name stem {stem:?}",
                self.id
            ));
        }
        if !is_identifier(&self.id) {
            p.push(format!("id {:?} contains invalid characters", self.id));
        }
        if !is_major_minor(&self.kernel) {
            p.push(format!("kernel {:?} must look like \"6.1\"", self.kernel));
        }
        if self.arch.trim().is_empty() {
            p.push("arch must not be empty");
        }

        self.validate_repo(p);
        self.validate_layout(p);

        if self.kmi.android_release().is_none() {
            p.push(format!(
                "kmi.branch {:?} must look like \"android14-6.1\"",
                self.kmi.branch
            ));
        }
        if !is_identifier(&self.build.signing_key) {
            p.push(format!(
                "build.signing_key {:?} contains invalid characters",
                self.build.signing_key
            ));
        }
        if !is_relative_path(&self.kmi.stg) {
            p.push("kmi.stg must be a relative path");
        }
        for list in &self.kmi.symbol_lists {
            if !is_relative_path(list) {
                p.push(format!(
                    "kmi.symbol_lists entry {list:?} must be a relative path"
                ));
            }
        }

        let tc = &self.toolchain;
        if tc.prebuilts_ref.trim().is_empty() {
            p.push("toolchain.prebuilts_ref must not be empty");
        }
        if let Some(manifest) = &tc.manifest
            && (manifest.url.trim().is_empty() || manifest.branch.trim().is_empty())
        {
            p.push("toolchain.manifest needs url and branch");
        } else if let Some(manifest) = &tc.manifest {
            require_url(&manifest.url, "toolchain.manifest.url", p);
        }
        if !tc.components.iter().any(|c| c == "clang") {
            p.push("toolchain.components must include \"clang\"");
        }
        let has_rust_component = tc
            .components
            .iter()
            .any(|c| c == "rust" || c == "rust-toolchain");
        match (&tc.rust, has_rust_component) {
            (RustSpec::None, true) => {
                p.push("toolchain.rust is \"none\" but components include a rust component")
            }
            (RustSpec::Tree | RustSpec::Version(_), false) => p.push(
                "toolchain.rust is set but components include neither \"rust\" nor \"rust-toolchain\"",
            ),
            _ => {}
        }
        if let Some(toolchains) = toolchains {
            for component in &tc.components {
                if !toolchains.component.contains_key(component) {
                    p.push(format!(
                        "toolchain component {component:?} is not defined in toolchains.toml"
                    ));
                }
            }
        }
        for (component, subdir) in &tc.subdirs {
            if !tc.components.contains(component) {
                p.push(format!(
                    "toolchain.subdirs key {component:?} is not in toolchain.components"
                ));
            }
            if !is_relative_path(subdir) {
                p.push(format!(
                    "toolchain.subdirs.{component} {subdir:?} must be a relative path"
                ));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for component in &tc.components {
            if !seen.insert(component) {
                p.push(format!("toolchain component {component:?} is listed twice"));
            }
        }

        if self.build.targets.is_empty() {
            p.push("build.targets must not be empty");
        }
        if !is_relative_path(&self.build.image) {
            p.push("build.image must be a relative path");
        }
    }

    fn validate_repo(&self, p: &mut Problems) {
        match &self.repo {
            Repo::Git {
                url,
                branch,
                tag_glob,
            } => {
                require_url(url, "repo.url", p);
                if branch.trim().is_empty() {
                    p.push("repo.branch must not be empty");
                }
                if tag_glob.as_deref().is_some_and(|g| g.trim().is_empty()) {
                    p.push("repo.tag_glob must not be empty when set");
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
                require_url(url, "repo.url", p);
                if branch.trim().is_empty() {
                    p.push("repo.branch must not be empty");
                }
                if !is_relative_path(file) {
                    p.push("repo.file must be a relative path");
                }
                if kernel_project.trim().is_empty() {
                    p.push("repo.kernel_project must not be empty");
                }
                if !projects.contains(kernel_project) {
                    p.push(format!(
                        "repo.projects must include the kernel project {kernel_project:?}"
                    ));
                }
            }
            Repo::Repos { projects, .. } => {
                if projects.is_empty() {
                    p.push("repo.projects must not be empty for kind = \"repos\"");
                }
                for project in projects {
                    require_url(&project.url, "repo.projects.url", p);
                    if project.revision.trim().is_empty() {
                        p.push(format!("repo project {} needs a revision", project.url));
                    }
                    if project.path != "." && !is_relative_path(&project.path) {
                        p.push(format!(
                            "repo project path {:?} must be a relative path",
                            project.path
                        ));
                    }
                }
                let kernel_dir = &self.layout.kernel_dir;
                if !projects
                    .iter()
                    .any(|project| path_contains(&project.path, kernel_dir))
                {
                    p.push(format!(
                        "layout.kernel_dir {kernel_dir:?} is not inside any repo.projects path"
                    ));
                }
            }
        }
    }

    fn validate_layout(&self, p: &mut Problems) {
        let layout = &self.layout;
        if layout.kernel_dir != "." && !is_relative_path(&layout.kernel_dir) {
            p.push("layout.kernel_dir must be a relative path");
        }
        let mut files = vec![("layout.constants", &layout.constants)];
        if let Some(file) = &layout.kmi_generation_file {
            files.push(("layout.kmi_generation_file", file));
        }
        for (name, file) in files {
            if !is_relative_path(&file.file) {
                p.push(format!("{name}.file must be a relative path"));
            }
            if file
                .clang_from
                .as_deref()
                .is_some_and(|v| v.trim().is_empty())
            {
                p.push(format!("{name}.clang_from must not be empty when set"));
            }
        }
        if !is_relative_path(&layout.defconfig) {
            p.push("layout.defconfig must be a relative path");
        }
        for file in &layout.protected_exports {
            if !is_relative_path(file) {
                p.push(format!(
                    "layout.protected_exports entry {file:?} must be a relative path"
                ));
            }
        }
    }
}

pub(crate) fn path_contains(parent: &str, child: &str) -> bool {
    let parent = normalize(parent);
    let child = normalize(child);
    parent == "." || parent == child || child.starts_with(&format!("{parent}/"))
}

pub(crate) fn normalize(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// A repository URL that source trust accepts ([`super::trust::normalize`]).
fn require_url(url: &str, name: &str, p: &mut Problems) {
    if let Err(reason) = super::trust::normalize(url) {
        p.push(format!("{name} {url:?} {reason}"));
    }
}

fn is_major_minor(value: &str) -> bool {
    let mut parts = value.split('.');
    let ok = |part: Option<&str>| {
        part.is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    };
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}
