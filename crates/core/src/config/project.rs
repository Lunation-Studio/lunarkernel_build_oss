// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Flavor, PROJECT_FILE, Problems, trust};
use crate::build::release;
use crate::build::vendor_manifest::is_vendor_id;
use crate::infra::error::ConfigError;
use crate::source::version::Date;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// `[general]`, `[container]`, `[ak3]`, `[ccache]` and `[qemu]` and each
    /// of their keys may be left out: lunar's defaults are the values this
    /// tool defines in the matching configuration type.
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub container: Container,
    #[serde(default)]
    pub ak3: Ak3,
    /// `[policy]` may be left out too; its defaults are the cautious
    /// choice for a project that has not decided.
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub ccache: Ccache,
    #[serde(default)]
    pub qemu: Qemu,
    /// Where to fetch each vendor repository from; what a vendor holds is
    /// in its own `vendor.toml`. Read when absent so that validation, not
    /// the parser, says that a project names none (`lunar init` writes
    /// lunar.toml with the entry in a comment).
    #[serde(default, rename = "vendor")]
    pub vendors: Vec<VendorEntry>,
    pub release: Release,
    /// External git inputs of vendor module groups (`external`), locked
    /// by commit in lunar.lock.
    #[serde(default, rename = "external", skip_serializing_if = "Vec::is_empty")]
    pub externals: Vec<External>,
    /// Device data repositories (`devices`): stock module set metadata,
    /// locked by commit in lunar.lock; none when absent.
    #[serde(default, rename = "devices", skip_serializing_if = "Vec::is_empty")]
    pub device_data: Vec<DeviceData>,
    /// Index repositories that the project reads after the official one
    /// (`index`), in this order; none when absent.
    #[serde(default, rename = "index", skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<IndexEntry>,
    #[serde(default)]
    pub plugins: Plugins,
    #[serde(default)]
    pub allow: AllowConfig,
    /// `[lints]`: the level of a lint, note or warning code, or of the
    /// `lints` and `notes` groups, for everyone who builds the project
    /// (`allow`, `warn` or `deny`; `docs/en/spec/errors.md`). `--strict` and CI
    /// keep every lint an error.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lints: BTreeMap<String, crate::build::levels::Setting>,
    /// `[tool]`: where `lunar tool install` builds lunar from.
    #[serde(default)]
    pub tool: ToolConfig,
}

/// `[tool]`: the build repository of the lunar this project pins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolConfig {
    /// The repository `lunar lock --tool` writes to `lunar.lock [lunar]
    /// url` and `lunar tool install` builds from; lunar's own
    /// ([`crate::tool::OFFICIAL_URL`]) when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The local clone that supplies the locked `lunar` command source, relative to the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<PathBuf>,
}

impl ToolConfig {
    /// `url`, or lunar's own build repository.
    pub fn url(&self) -> &str {
        self.url.as_deref().unwrap_or(crate::tool::OFFICIAL_URL)
    }
}

/// `[allow]`: settings of the exemption entries in `allow/` directories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowConfig {
    /// `YYYY-MM-DD`: permanent entries last reviewed before this date must
    /// be reviewed again. Set to the day of each long-term kernel rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_after: Option<String>,
}

impl AllowConfig {
    /// `review_after` as a date; `None` when absent or invalid (validation
    /// reports an invalid one).
    pub fn review_after_date(&self) -> Option<Date> {
        self.review_after.as_deref().and_then(|d| d.parse().ok())
    }
}

/// One `external`: a git repository a vendor module group builds from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    pub id: String,
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    /// The directory of the repository that holds the input, such as
    /// `wlan/qcacld-3.0` of a source repository with several components;
    /// the whole repository when absent. Builds see only this directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// One entry of `devices`: a device data repository (docs/en/spec/devices.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceData {
    pub url: String,
    /// The branch, tag or commit `lunar devices lock` resolves.
    #[serde(rename = "ref")]
    pub reference: String,
}

/// One entry of `index`: an index repository that the project reads,
/// under a name of the project's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexEntry {
    /// What the project calls it: `<name>/<id>` names a vendor it lists.
    pub name: String,
    pub url: String,
}

/// A repository subdirectory of an external: relative, '/'-separated, with
/// no empty, `.` or `..` components; letters, digits, '.', '_', '+' and '-'.
pub fn is_external_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
        })
}

/// An external id: lower-case letters, digits, '.', '_' and '-', starting
/// with a letter or digit.
pub fn is_external_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// `[plugins]`: where `lunar plugin` looks for plugin directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugins {
    /// Directories relative to the project root; each subdirectory with a plugin.toml is a plugin.
    #[serde(default = "default_plugin_paths")]
    pub paths: Vec<String>,
    /// Whether lunar.toml still writes `repos`, the plugin repositories
    /// that vendors replace: an error that says how to move them.
    #[serde(
        default,
        rename = "repos",
        skip_serializing,
        deserialize_with = "present"
    )]
    pub legacy_repos: bool,
}

impl Default for Plugins {
    fn default() -> Self {
        Self {
            paths: default_plugin_paths(),
            legacy_repos: false,
        }
    }
}

/// `true` for any value: the key is written.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

fn default_plugin_paths() -> Vec<String> {
    vec!["plugins".to_string()]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct General {
    #[serde(default = "default_home")]
    pub home: String,
    #[serde(default)]
    pub runner: Runner,
    #[serde(default)]
    pub jobs: Jobs,
    /// Generate the MODULE_* information of feature objects automatically.
    #[serde(default = "default_true")]
    pub generate_modinfo: bool,
    /// Group the features of lunar/Kconfig into one menu per subsystem.
    /// Off until the generator's output has been compared byte for byte with the handwritten one.
    #[serde(default)]
    pub subsystem_menus: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            home: default_home(),
            runner: Runner::default(),
            jobs: Jobs::default(),
            generate_modinfo: true,
            subsystem_menus: false,
        }
    }
}

/// make -j policy: a fixed count, all cores, half of them, or `auto`
/// (all cores on CI, half of them elsewhere). `0` is accepted as `all`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Jobs {
    #[default]
    Auto,
    Half,
    All,
    Count(u32),
}

impl Jobs {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "half" => Ok(Self::Half),
            "all" => Ok(Self::All),
            _ => match value.parse::<u32>() {
                Ok(0) => Ok(Self::All),
                Ok(n) => Ok(Self::Count(n)),
                Err(_) => Err(format!(
                    "jobs must be a number, \"auto\", \"half\" or \"all\", not {value:?}"
                )),
            },
        }
    }

    pub fn resolve(self, cpus: u32, ci: bool) -> u32 {
        let cpus = cpus.max(1);
        let half = (cpus / 2).max(1);
        match self {
            Self::Count(n) => n,
            Self::All => cpus,
            Self::Half => half,
            Self::Auto if ci => cpus,
            Self::Auto => half,
        }
    }
}

impl std::fmt::Display for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Half => f.write_str("half"),
            Self::All => f.write_str("all"),
            Self::Count(n) => write!(f, "{n}"),
        }
    }
}

impl Serialize for Jobs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Count(n) => serializer.serialize_u32(*n),
            other => serializer.serialize_str(&other.to_string()),
        }
    }
}

impl<'de> Deserialize<'de> for Jobs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(u32),
            Text(String),
        }
        match Raw::deserialize(deserializer).map_err(|_| {
            serde::de::Error::custom("jobs must be a number, \"auto\", \"half\" or \"all\"")
        })? {
            Raw::Number(n) => Ok(Jobs::parse(&n.to_string()).map_err(serde::de::Error::custom)?),
            Raw::Text(text) => Jobs::parse(&text).map_err(serde::de::Error::custom),
        }
    }
}

/// True when running on a CI service (GitHub Actions and most others set CI=true).
pub fn in_ci() -> bool {
    ["CI", "GITHUB_ACTIONS"]
        .iter()
        .any(|key| std::env::var(key).is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1"))
}

fn default_true() -> bool {
    true
}

fn default_home() -> String {
    ".lunar".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    #[default]
    Auto,
    Container,
    Host,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Container {
    #[serde(default)]
    pub engine: Engine,
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default)]
    pub storage_driver: StorageDriver,
}

impl Default for Container {
    fn default() -> Self {
        Self {
            engine: Engine::default(),
            image: default_image(),
            storage_driver: StorageDriver::default(),
        }
    }
}

fn default_image() -> String {
    "lunar-build-env".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageDriver {
    #[default]
    Overlay,
    Vfs,
}

impl StorageDriver {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageDriver::Overlay => "overlay",
            StorageDriver::Vfs => "vfs",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Auto,
    Podman,
    Docker,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ak3 {
    #[serde(default = "default_ak3_repo")]
    pub repo: String,
    #[serde(default = "default_ak3_ref", rename = "ref")]
    pub reference: String,
}

impl Default for Ak3 {
    fn default() -> Self {
        Self {
            repo: default_ak3_repo(),
            reference: default_ak3_ref(),
        }
    }
}

fn default_ak3_repo() -> String {
    "https://github.com/osm0sis/AnyKernel3".to_string()
}

fn default_ak3_ref() -> String {
    "master".to_string()
}

/// `[policy]`: choices that relax a protection of the kernel; each is off
/// unless the project turns it on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Delete the protected exports list before a profile build, so that
    /// vendor modules may export the symbols GKI protects.
    #[serde(default)]
    pub remove_protected_exports: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ccache {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ccache_size")]
    pub max_size: String,
}

impl Default for Ccache {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size: default_ccache_size(),
        }
    }
}

fn default_ccache_size() -> String {
    "5G".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Qemu {
    #[serde(default = "default_busybox_url")]
    pub busybox_url: String,
    #[serde(default = "default_busybox_sha256")]
    pub busybox_sha256: String,
    #[serde(default = "default_true")]
    pub boot_after_build: bool,
}

impl Default for Qemu {
    fn default() -> Self {
        Self {
            busybox_url: default_busybox_url(),
            busybox_sha256: default_busybox_sha256(),
            boot_after_build: true,
        }
    }
}

/// busybox-static 1:1.37.0-6+b9 (Debian trixie, arm64) from snapshot.debian.org.
fn default_busybox_url() -> String {
    "https://snapshot.debian.org/file/6d31276d7d9ae8fd1fd27b9b368bef89e7677d62".to_string()
}

fn default_busybox_sha256() -> String {
    "c833be48abfa16bc19c4966ec93e289ff1ce5d2f1476cad3a57bd105378cd15c".to_string()
}

/// The ID of the vendor that owns the root feature namespace.
pub const LUNAR_VENDOR: &str = "lunar";

/// How the validation problem of a lunar.toml without the [`LUNAR_VENDOR`]
/// entry starts: the one problem that `lunar vendor add` loads a project
/// with ([`super::Project::load_without_lunar_vendor`]).
pub(crate) const VENDOR_MISSING: &str = "vendor is missing";

/// The placeholder of a vendor `ref` for the KMI branch.
pub const BRANCH_PLACEHOLDER: &str = "{branch}";

/// One entry of the `vendor` list: where a vendor repository is fetched from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorEntry {
    pub id: String,
    pub url: String,
    /// The local clone, relative to the project directory.
    pub local: String,
    /// The branch of a source repository vendor, with [`BRANCH_PLACEHOLDER`]
    /// for the KMI branch (`refs/heads/lunar/{branch}`): `lunar vendor
    /// lock` locks one commit per KMI branch. The `lunar` vendor has none;
    /// it locks its local `main`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The release tag of a vendor locked at one commit: `lunar vendor
    /// lock` locks the commit that `refs/tags/<tag>` of its local clone
    /// peels to instead of its local `main`. Not written beside `ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

impl VendorEntry {
    /// `ref` with the KMI branch `branch` in place of the placeholder;
    /// `None` for the `lunar` vendor.
    pub fn ref_for(&self, branch: &str) -> Option<String> {
        self.reference
            .as_ref()
            .map(|template| template.replace(BRANCH_PLACEHOLDER, branch))
    }
}

/// Why `template` is not a vendor `ref`: a full branch ref with exactly
/// one [`BRANCH_PLACEHOLDER`] and no other brace.
pub fn vendor_ref_problem(template: &str) -> Option<&'static str> {
    if !template.starts_with("refs/heads/") {
        return Some("must start with refs/heads/");
    }
    if template.matches(BRANCH_PLACEHOLDER).count() != 1 {
        return Some("must hold {branch} exactly once");
    }
    let rest = template.replacen(BRANCH_PLACEHOLDER, "", 1);
    if rest.contains(['{', '}']) {
        return Some("must not hold a brace other than {branch}");
    }
    if rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some("must not hold whitespace or control characters");
    }
    (!is_branch_ref(&template.replace(BRANCH_PLACEHOLDER, "branch")))
        .then_some("must expand to a valid Git branch ref")
}

/// A full ref under `refs/heads/` obeying Git's refname rules.
pub(super) fn is_branch_ref(reference: &str) -> bool {
    reference.starts_with("refs/heads/")
        && !reference.ends_with('.')
        && !reference.contains("..")
        && !reference.contains("@{")
        && !reference.contains(['^', '~', ':', '?', '*', '[', '\\'])
        && !reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        && reference
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// `path` with its `.` and `..` components applied, for comparing the
/// `local` directories of two vendors without reading the file system.
fn lexical(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// The product name: `{name}` of the channel templates, the `-<name>` of
    /// the uname of a profile with `uname = "lunar"`, and the build user.
    pub name: String,
    /// The release channels by name; the built-in stable, beta and nightly
    /// channels when absent ([`default_channels`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<BTreeMap<String, ChannelSpec>>,
    pub gki: ReleaseLine,
    pub ogki: ReleaseLine,
}

/// One release channel of `[release] channels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSpec {
    /// The template of the part of `uname -r` after the KMI prefix.
    pub uname: String,
    /// Builds of the channel leave the maintainers: private features (by
    /// their own visibility, otherwise their vendor's) are refused.
    #[serde(default)]
    pub external: bool,
}

/// The channels a `lunar.toml` without `[release] channels` has.
pub fn default_channels() -> BTreeMap<String, ChannelSpec> {
    // stable and beta builds are published, so they leave the maintainers.
    let daily = |channel: &str| ChannelSpec {
        uname: format!("{{name}}-{channel}-{{yymmdd}}.{{n}}-g{{commit}}"),
        external: true,
    };
    BTreeMap::from([
        ("beta".to_string(), daily("beta")),
        (
            "nightly".to_string(),
            ChannelSpec {
                uname: "{name}-nightly-{yy}w{ww}{x}-g{commit}".to_string(),
                external: false,
            },
        ),
        ("stable".to_string(), daily("stable")),
    ])
}

impl Release {
    pub fn line(&self, flavor: Flavor) -> &ReleaseLine {
        match flavor {
            Flavor::Gki => &self.gki,
            Flavor::Ogki => &self.ogki,
        }
    }

    /// The configured channels, or the built-in ones.
    pub fn channels(&self) -> BTreeMap<String, ChannelSpec> {
        self.channels.clone().unwrap_or_else(default_channels)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLine {
    pub public_repo: String,
    pub package_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_warning: Option<String>,
}

impl ProjectConfig {
    /// The `lunar` entry of the vendor list (validated to exist).
    pub fn lunar_vendor(&self) -> &VendorEntry {
        self.vendor(LUNAR_VENDOR)
            .expect("lunar.toml validation requires the lunar vendor")
    }

    /// The vendors of source repositories, locked per KMI branch: the
    /// entries with `ref`, in ID order.
    pub fn branch_vendors(&self) -> Vec<&VendorEntry> {
        let mut out: Vec<&VendorEntry> = self
            .vendors
            .iter()
            .filter(|v| v.reference.is_some())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// The vendors locked at one commit of their local clone's `main`: the
    /// entries without `ref`, `lunar` first, then the others (repositories
    /// with features and vendors without features alike) in ID order.
    pub fn single_vendors(&self) -> Vec<&VendorEntry> {
        let mut out: Vec<&VendorEntry> = self
            .vendors
            .iter()
            .filter(|v| v.reference.is_none())
            .collect();
        out.sort_by(|a, b| (a.id != LUNAR_VENDOR, &a.id).cmp(&(b.id != LUNAR_VENDOR, &b.id)));
        out
    }

    pub fn vendor(&self, id: &str) -> Option<&VendorEntry> {
        self.vendors.iter().find(|v| v.id == id)
    }

    /// The sort key of the entry `id` in what a build writes once per
    /// repository (submenus, `vendors` rows, header installs, hints):
    /// `lunar` first, then the entries in the order lunar.toml writes
    /// them, an unknown ID last.
    pub fn written_rank(&self, id: &str) -> (bool, usize) {
        let at = self.vendors.iter().position(|v| v.id == id);
        (id != LUNAR_VENDOR, at.unwrap_or(usize::MAX))
    }

    pub(crate) fn validate(&self, p: &mut Problems) {
        if let Err(refused) = crate::build::levels::check_project(&self.lints) {
            p.push(format!("lints.{refused}"));
        }
        if self.general.home.trim().is_empty() {
            p.push("general.home must not be empty");
        }
        if self.container.image.trim().is_empty() {
            p.push("container.image must not be empty");
        } else if !is_image_name(&self.container.image) {
            p.push(format!(
                "container.image {:?} must be a plain image name (no registry, tag or digest)",
                self.container.image
            ));
        }
        if let Some(reason) = https_problem(&self.ak3.repo) {
            p.push(format!("ak3.repo {:?} {reason}", self.ak3.repo));
        }
        if self.ak3.reference.trim().is_empty()
            || self.ak3.reference.contains(char::is_whitespace)
            || self.ak3.reference.starts_with('-')
        {
            p.push(format!(
                "ak3.ref {:?} must be a branch, tag or commit name",
                self.ak3.reference
            ));
        }
        if !is_size(&self.ccache.max_size) {
            p.push(format!(
                "ccache.max_size {:?} must look like \"5G\"",
                self.ccache.max_size
            ));
        }
        if let Some(url) = &self.tool.url
            && let Err(reason) = trust::normalize(url)
        {
            p.push(format!("tool.url {url:?} {reason}"));
        }
        if let Some(reason) = https_problem(&self.qemu.busybox_url) {
            p.push(format!(
                "qemu.busybox_url {:?} {reason}",
                self.qemu.busybox_url
            ));
        }
        if !is_sha256(&self.qemu.busybox_sha256) {
            p.push("qemu.busybox_sha256 must be 64 lowercase hex digits");
        }
        for (i, vendor) in self.vendors.iter().enumerate() {
            if !is_vendor_id(&vendor.id) {
                p.push(format!(
                    "vendor {:?}: id must be lower-case letters, digits and '-', starting with a letter or digit",
                    vendor.id
                ));
            } else if self.vendors[..i].iter().any(|v| v.id == vendor.id) {
                p.push(format!("vendor {}: listed more than once", vendor.id));
            }
            if let Err(reason) = trust::normalize(&vendor.url) {
                p.push(format!(
                    "vendor {}: url {:?} {reason}",
                    vendor.id, vendor.url
                ));
            }
            if vendor.local.trim().is_empty() || !Path::new(&vendor.local).is_relative() {
                p.push(format!(
                    "vendor {}: local {:?} must be a non-empty path relative to the project directory",
                    vendor.id, vendor.local
                ));
            } else if self.vendors[..i]
                .iter()
                .any(|v| lexical(Path::new(&v.local)) == lexical(Path::new(&vendor.local)))
            {
                p.push(format!(
                    "vendor {}: local {:?} is the clone of another vendor too",
                    vendor.id, vendor.local
                ));
            }
            if let Ok(normalized) = trust::normalize(&vendor.url)
                && self.vendors[..i]
                    .iter()
                    .any(|v| trust::normalize(&v.url).ok().as_deref() == Some(&normalized))
            {
                p.push(format!(
                    "vendor {}: url {normalized} is the url of another vendor too",
                    vendor.id
                ));
            }
            match &vendor.reference {
                Some(_) if vendor.id == LUNAR_VENDOR => p.push(format!(
                    "vendor {LUNAR_VENDOR}: ref is not written; the {LUNAR_VENDOR} vendor is locked at the main branch of its local clone"
                )),
                Some(template) => {
                    if let Some(reason) = vendor_ref_problem(template) {
                        p.push(format!(
                            "vendor {}: ref {template:?} {reason} (write ref = \"refs/heads/lunar/{BRANCH_PLACEHOLDER}\")",
                            vendor.id
                        ));
                    }
                }
                // Without ref: `lunar` is the vendor with features, any other
                // a vendor without features, both locked at their local
                // clone's main. Whether its vendor.toml agrees is checked
                // when it is locked, not here.
                None => {}
            }
            if let Some(tag) = &vendor.tag {
                if vendor.reference.is_some() {
                    p.push(format!(
                        "vendor {}: tag and ref are not written together; a vendor with ref is locked per KMI branch, one with tag at the commit of the tag",
                        vendor.id
                    ));
                } else if !crate::index::format::is_tag(tag) {
                    p.push(format!(
                        "vendor {}: tag {tag:?} must be a tag name: letters, digits, '.', '_', '+', '-' and '/' between names that do not start with '.' or end with .lock",
                        vendor.id
                    ));
                }
            }
        }
        if self.vendor(LUNAR_VENDOR).is_none() {
            p.push(format!(
                "{VENDOR_MISSING}: add the vendor repository that holds the features with `lunar vendor add {LUNAR_VENDOR}` where an index lists it, or name it as vendor = [{{ id = {LUNAR_VENDOR:?}, local = ..., url = ... }}] (lunar init leaves an example in a comment)"
            ));
        }
        for flavor in [Flavor::Gki, Flavor::Ogki] {
            let line = self.release.line(flavor);
            let valid_repo = line
                .public_repo
                .split_once('/')
                .is_some_and(|(owner, name)| {
                    !owner.is_empty() && !name.is_empty() && !name.contains('/')
                });
            if !valid_repo {
                p.push(format!(
                    "release.{flavor}.public_repo must look like \"owner/name\""
                ));
            }
            if line.package_prefix.trim().is_empty() {
                p.push(format!("release.{flavor}.package_prefix must not be empty"));
            }
        }
        for problem in release::config_problems(&self.release) {
            p.push(problem);
        }
        for (index, external) in self.externals.iter().enumerate() {
            if !is_external_id(&external.id) {
                p.push(format!(
                    "external {:?}: id must be lower-case letters, digits, '.', '_' and '-'",
                    external.id
                ));
            }
            if self.externals[..index].iter().any(|e| e.id == external.id) {
                p.push(format!(
                    "external {} is declared more than once",
                    external.id
                ));
            }
            if let Some(reason) = https_problem(&external.url) {
                p.push(format!(
                    "external {}: url {:?} {reason}",
                    external.id, external.url
                ));
            }
            if external.reference.trim().is_empty()
                || external.reference.contains(char::is_whitespace)
                || external.reference.starts_with('-')
            {
                p.push(format!(
                    "external {}: ref {:?} must be a branch, tag or commit name",
                    external.id, external.reference
                ));
            }
            if let Some(path) = &external.path
                && !is_external_path(path)
            {
                p.push(format!(
                    "external {}: path {path:?} must be a relative directory of the repository (no empty, '.' or '..' parts)",
                    external.id
                ));
            }
        }
        for (index, data) in self.device_data.iter().enumerate() {
            match trust::normalize(&data.url) {
                Err(reason) => p.push(format!("devices: url {:?} {reason}", data.url)),
                Ok(normalized) => {
                    if self.device_data[..index]
                        .iter()
                        .any(|d| trust::normalize(&d.url).ok().as_deref() == Some(&normalized))
                    {
                        p.push(format!("devices: {normalized} is listed more than once"));
                    }
                }
            }
            if data.reference.trim().is_empty()
                || data.reference.contains(char::is_whitespace)
                || data.reference.starts_with('-')
            {
                p.push(format!(
                    "devices {}: ref {:?} must be a branch, tag or commit name",
                    data.url, data.reference
                ));
            }
        }
        for (at, index) in self.indexes.iter().enumerate() {
            if !is_vendor_id(&index.name) {
                p.push(format!(
                    "index {:?}: name must be lower-case letters, digits and '-', starting with a letter or digit",
                    index.name
                ));
            } else if index.name == crate::index::OFFICIAL_NAME {
                p.push(format!(
                    "index {}: the name is the official index's, which every project reads; choose another name",
                    index.name
                ));
            }
            if self.indexes[..at].iter().any(|i| i.name == index.name) {
                p.push(format!("index {} is listed more than once", index.name));
            }
            let key = |url: &str| trust::normalize(url).ok().map(|u| u.to_ascii_lowercase());
            match https_problem(&index.url) {
                Some(reason) => p.push(format!(
                    "index {}: url {:?} {reason}",
                    index.name, index.url
                )),
                None if key(&index.url) == key(crate::index::OFFICIAL_INDEX) => p.push(format!(
                    "index {}: url is the official index, which every project reads as {}; remove the entry",
                    index.name,
                    crate::index::OFFICIAL_NAME
                )),
                None if self.indexes[..at]
                    .iter()
                    .any(|i| key(&i.url) == key(&index.url)) =>
                {
                    p.push(format!(
                        "index {}: url {} is listed by another index entry",
                        index.name, index.url
                    ));
                }
                None => {}
            }
        }
        if self.plugins.legacy_repos {
            p.push(
                "plugins.repos: plugin repositories are no longer supported; move each entry into the vendor list as { id = \"<id>\", local = \"<clone>\", url = \"<url>\" } and run `lunar vendor lock`",
            );
        }
        if let Some(date) = &self.allow.review_after
            && let Err(err) = date.parse::<Date>()
        {
            p.push(format!("allow.review_after: {err}"));
        }
        if self
            .release
            .ogki
            .install_warning
            .as_deref()
            .is_none_or(|w| w.trim().is_empty())
        {
            p.push("release.ogki.install_warning is required");
        }
    }
}

/// The error for the `[vendor]` table of an older `lunar.toml`, with the
/// vendor list that replaces it; `None` when `text` has no such table.
pub(crate) fn legacy_vendor_table(text: &str) -> Option<ConfigError> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let old = table.get("vendor")?.as_table()?;
    let quoted = |key: &str| {
        let value = old.get(key).and_then(toml::Value::as_str).unwrap_or("");
        toml::Value::String(value.to_string()).to_string()
    };
    let mut message = format!(
        "{PROJECT_FILE}: the [vendor] table is the old format; replace it with a vendor list:\n\n\
         vendor = [\n  {{\n    id = \"{LUNAR_VENDOR}\",\n    local = {},\n    url = {},\n  }},\n]\n",
        quoted("local"),
        quoted("repo"),
    );
    let switches: Vec<String> = ["generate_modinfo", "subsystem_menus"]
        .iter()
        .filter_map(|key| old.get(*key).map(|value| format!("{key} = {value}")))
        .collect();
    if !switches.is_empty() {
        message.push_str(&format!(
            "\nand move {} into [general].",
            switches.join(", ")
        ));
    }
    Some(
        ConfigError::new(message)
            .with_at(crate::infra::error::location(PROJECT_FILE, None, Some("vendor")))
            .with_code("config.vendor_table")
            .with_hint("replace the [vendor] table of lunar.toml with the vendor list shown in the message")
            .with_next("lunar vendor show"),
    )
}

/// Why `url` is not an https URL that source trust accepts
/// ([`trust::normalize`]); `None` when it is one.
pub fn https_problem(url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return Some("must be an https URL".to_string());
    }
    trust::normalize(url).err()
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

fn is_image_name(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !value.starts_with(['-', '_', '.'])
}

fn is_size(value: &str) -> bool {
    let digits = value.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && matches!(&value[digits..], "" | "K" | "M" | "G" | "T")
}

#[cfg(test)]
mod tests {
    fn fixture_project() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
    }

    use super::{General, Plugins, Policy, ProjectConfig};

    fn workspace_config(extra: &str) -> ProjectConfig {
        let path = fixture_project().join("lunar.toml");
        let text = std::fs::read_to_string(path).unwrap();
        toml::from_str(&format!("{text}\n{extra}")).unwrap()
    }

    #[test]
    fn plugin_paths_default_without_the_table() {
        assert_eq!(workspace_config("").plugins.paths, ["plugins"]);
    }

    #[test]
    fn plugin_paths_default_in_an_empty_table() {
        assert_eq!(workspace_config("[plugins]\n").plugins.paths, ["plugins"]);
        let set = workspace_config("[plugins]\npaths = [\"a\", \"b\"]\n");
        assert_eq!(set.plugins.paths, ["a", "b"]);
        assert!(toml::from_str::<Plugins>("other = 1\n").is_err());
    }

    #[test]
    fn protected_exports_are_kept_unless_the_project_says_otherwise() {
        let text = std::fs::read_to_string(fixture_project().join("lunar.toml")).unwrap();
        let without: String = text
            .lines()
            .filter(|line| *line != "[policy]" && !line.starts_with("remove_protected_exports"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_ne!(without, text, "the fixture writes [policy]");
        let config: ProjectConfig = toml::from_str(&without).unwrap();
        assert!(!config.policy.remove_protected_exports);
        let empty: Policy = toml::from_str("").unwrap();
        assert!(!empty.remove_protected_exports);
        assert!(workspace_config("").policy.remove_protected_exports);
    }

    /// The problems of the fixture's lunar.toml with `vendors` as its
    /// vendor list.
    fn vendor_problems(vendors: &str) -> Vec<String> {
        let path = fixture_project().join("lunar.toml");
        let text = std::fs::read_to_string(path).unwrap();
        let start = text.find("\nvendor = [").unwrap();
        let end = start + text[start..].find("\n]\n").unwrap() + 3;
        let text = format!(
            "{}\nvendor = [\n{vendors}\n]\n{}",
            &text[..start],
            &text[end..]
        );
        let config: ProjectConfig = toml::from_str(&text).unwrap();
        let mut problems = Vec::new();
        config.validate(&mut crate::config::Problems::new(
            &mut problems,
            "lunar.toml",
        ));
        problems
    }

    const LUNAR: &str = "{ id = \"lunar\", local = \"../v\", url = \"https://e.org/v\" },";

    #[test]
    fn source_repositories_are_vendors_locked_per_kmi_branch() {
        let qcom = "{ id = \"qcom\", local = \"../q\", ref = \"refs/heads/lunar/{branch}\", url = \"https://e.org/q\" },";
        assert_eq!(
            vendor_problems(&format!("{LUNAR}\n{qcom}")),
            Vec::<String>::new()
        );
        let config: ProjectConfig = toml::from_str(&format!(
            "vendor = [{LUNAR}{qcom}]\n[release]\nname = \"n\"\ngki = {{ public_repo = \"a/b\", package_prefix = \"p\" }}\nogki = {{ public_repo = \"a/b\", package_prefix = \"p\" }}\n"
        ))
        .unwrap();
        let ids: Vec<&str> = config
            .branch_vendors()
            .iter()
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(ids, ["qcom"]);
        assert_eq!(
            config
                .vendor("qcom")
                .unwrap()
                .ref_for("android14-6.1")
                .as_deref(),
            Some("refs/heads/lunar/android14-6.1")
        );
        assert_eq!(config.lunar_vendor().ref_for("android14-6.1"), None);
    }

    #[test]
    fn the_lunar_vendor_has_no_ref() {
        let problems = vendor_problems(
            "{ id = \"lunar\", local = \"../v\", ref = \"refs/heads/{branch}\", url = \"https://e.org/v\" },",
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("vendor lunar: ref is not written")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_entry_without_ref_is_a_single_commit_vendor_without_features() {
        let tools = "{ id = \"tools\", local = \"../t\", url = \"https://e.org/t\" },";
        let extra = "{ id = \"extra\", local = \"../x\", url = \"https://e.org/x\" },";
        let qcom = "{ id = \"qcom\", local = \"../q\", ref = \"refs/heads/lunar/{branch}\", url = \"https://e.org/q\" },";
        assert_eq!(
            vendor_problems(&format!("{tools}\n{LUNAR}\n{qcom}\n{extra}")),
            Vec::<String>::new()
        );
        let config: ProjectConfig = toml::from_str(&format!(
            "vendor = [{tools}{qcom}{LUNAR}{extra}]\n[release]\nname = \"n\"\ngki = {{ public_repo = \"a/b\", package_prefix = \"p\" }}\nogki = {{ public_repo = \"a/b\", package_prefix = \"p\" }}\n"
        ))
        .unwrap();
        let ids =
            |list: Vec<&super::VendorEntry>| list.iter().map(|v| v.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(config.single_vendors()), ["lunar", "extra", "tools"]);
        assert_eq!(ids(config.branch_vendors()), ["qcom"]);
    }

    #[test]
    fn a_tag_is_a_tag_name_on_an_entry_without_ref() {
        let tagged =
            "{ id = \"tools\", local = \"../t\", tag = \"v1.0.0\", url = \"https://e.org/t\" },";
        assert_eq!(
            vendor_problems(&format!("{LUNAR}\n{tagged}")),
            Vec::<String>::new()
        );
        let both = "{ id = \"tools\", local = \"../t\", ref = \"refs/heads/lunar/{branch}\", tag = \"v1\", url = \"https://e.org/t\" },";
        assert_eq!(
            vendor_problems(&format!("{LUNAR}\n{both}")),
            [
                "lunar.toml: vendor tools: tag and ref are not written together; a vendor with ref is locked per KMI branch, one with tag at the commit of the tag"
            ]
        );
        for tag in ["v{1}", "v1.lock", "", "a..b", "v 1"] {
            let bad = format!(
                "{{ id = \"tools\", local = \"../t\", tag = {tag:?}, url = \"https://e.org/t\" }},"
            );
            let problems = vendor_problems(&format!("{LUNAR}\n{bad}"));
            assert!(
                problems.len() == 1
                    && problems[0].starts_with(&format!(
                        "lunar.toml: vendor tools: tag {tag:?} must be a tag name"
                    )),
                "{tag}: {problems:?}"
            );
        }
    }

    #[test]
    fn vendor_refs_name_one_branch_per_kmi_branch() {
        for (reference, reason) in [
            ("refs/tags/{branch}", "must start with refs/heads/"),
            ("refs/heads/lunar", "must hold {branch} exactly once"),
            (
                "refs/heads/{branch}/{branch}",
                "must hold {branch} exactly once",
            ),
            (
                "refs/heads/{branch}}",
                "must not hold a brace other than {branch}",
            ),
            (
                "refs/heads/a b/{branch}",
                "must not hold whitespace or control characters",
            ),
        ] {
            assert_eq!(
                super::vendor_ref_problem(reference),
                Some(reason),
                "{reference}"
            );
        }
        assert_eq!(super::vendor_ref_problem("refs/heads/lunar/{branch}"), None);
    }

    #[test]
    fn vendor_ref_templates_reject_git_revision_syntax_and_invalid_components() {
        for tail in [
            "{branch}..other",
            "{branch}@{",
            "{branch}^0",
            "{branch}~1",
            "{branch}:path",
            "{branch}?",
            "{branch}*",
            "{branch}[",
            "{branch}\\name",
            "{branch} name",
            "{branch}\tname",
            "{branch}\x7fname",
            ".hidden/{branch}",
            "{branch}.lock/topic",
            "{branch}/",
            "{branch}.",
            "{branch}//topic",
        ] {
            let template = format!("refs/heads/{tail}");
            let expanded = template.replace("{branch}", "android14-6.1");
            assert!(!super::is_branch_ref(&expanded), "{expanded:?}");
            assert!(
                super::vendor_ref_problem(&template).is_some(),
                "{template:?}"
            );
        }
        assert_eq!(
            super::vendor_ref_problem("refs/heads/{branch}.next/try+1"),
            None
        );
    }

    #[test]
    fn vendors_have_their_own_id_clone_and_url() {
        let problems = vendor_problems(&format!(
            "{LUNAR}\n{{ id = \"qcom\", local = \"../x/../v\", ref = \"refs/heads/{{branch}}\", url = \"https://e.org/v.git\" }},"
        ));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("is the clone of another vendor too")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("is the url of another vendor too")),
            "{problems:?}"
        );
    }

    #[test]
    fn generator_switches_default_to_this_repositorys_values() {
        let unset: General = toml::from_str("").unwrap();
        assert!(unset.generate_modinfo && !unset.subsystem_menus);
        let set: General =
            toml::from_str("generate_modinfo = false\nsubsystem_menus = true\n").unwrap();
        assert!(!set.generate_modinfo && set.subsystem_menus);
    }
}

/// One leaf value of the effective `lunar.toml` and where it comes from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigValue {
    /// The dotted key, such as `general.home`; an array is one value.
    pub key: String,
    pub value: serde_json::Value,
    /// `default` (lunar's default), `lunar.toml`, `environment` or
    /// `command line`.
    pub origin: &'static str,
}

/// The values `config` resolves to, each with its origin: `lunar.toml`
/// when `written` (the text of the project's lunar.toml) writes the key,
/// otherwise lunar's `default`.
pub fn config_values(written: &str, config: &ProjectConfig) -> Vec<ConfigValue> {
    let written: toml::Table = toml::from_str(written).unwrap_or_default();
    let resolved = toml::Table::try_from(config).unwrap_or_default();
    let mut out = Vec::new();
    flatten(&resolved, Some(&written), "", &mut out);
    out
}

fn flatten(
    table: &toml::Table,
    written: Option<&toml::Table>,
    prefix: &str,
    out: &mut Vec<ConfigValue>,
) {
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let written_value = written.and_then(|w| w.get(key));
        match value {
            toml::Value::Table(inner) => {
                flatten(
                    inner,
                    written_value.and_then(toml::Value::as_table),
                    &path,
                    out,
                );
            }
            _ => out.push(ConfigValue {
                key: path,
                value: serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
                origin: if written_value.is_some() {
                    "lunar.toml"
                } else {
                    "default"
                },
            }),
        }
    }
}
