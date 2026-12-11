// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::module_groups::{BuiltBy, SOURCE_GROUP_PREFIX};
use crate::config::project::is_branch_ref;
use crate::config::{LUNAR_VENDOR, ProjectConfig, VendorEntry, is_external_path, trust};
use crate::infra::error::{ConfigError, location};
use crate::plugin::Permission;
use crate::tool::Identity;

/// What a test runs on the path of lunar.lock right after
/// [`Lock::save_checked_then`] replaced it, as another writer would.
#[cfg(test)]
pub(crate) type AfterRename = Option<Box<dyn Fn(&Path)>>;

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_RENAME: std::cell::RefCell<AfterRename> =
        const { std::cell::RefCell::new(None) };
}

pub const LOCK_FILE: &str = "lunar.lock";
/// The version this lunar reads and writes. Another version is an error
/// before anything else of the lock is decoded ([`Lock::parse`]).
pub const LOCK_VERSION: u32 = 4;
/// How to move a version 3 lock to version 4 by hand.
const VERSION_3_HINT: &str = "lunar.lock is version 3; this lunar reads version 4 only. Move each `[plugins] repos` entry of lunar.toml into `vendor` (with `id`, `local` and `url`), delete the `plugin_repo` table and every `plugin` row whose `from` starts with `repo:`, set `version = 4`, then run `lunar lock --tool` and `lunar vendor lock` with this lunar, and check each plugin's new commit.";
/// How to move a version 1 or 2 lock to version 4.
const VERSION_1_2_HINT: &str = "a lunar that writes version 3 (any release before version 4) upgrades it: run `lunar vendor lock` with that lunar, then follow the version 3 steps";
/// The `from` of an entry that lunar.toml declares. The other values are
/// `vendor:<id>` and `addon:<url>` (the normalized URL of the addon).
pub const FROM_PROJECT: &str = "project";

/// Whether this process may change lunar.lock: `--locked` turns it off.
static LOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--locked`: from here on, a command that would change lunar.lock (or
/// confirm a flag of it in trust.toml) fails with `lock.locked` instead.
pub fn set_locked(locked: bool) {
    LOCKED.store(locked, std::sync::atomic::Ordering::Relaxed);
}

/// Whether [`set_locked`] forbids changing lunar.lock.
pub fn locked() -> bool {
    LOCKED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The error of a lock that `--locked` keeps from being written.
fn locked_error(path: &Path, created: bool) -> ConfigError {
    let what = if created {
        "would be created"
    } else {
        "would change"
    };
    ConfigError::new(format!(
        "{} {what}, and --locked forbids writing it",
        path.display()
    ))
    .with_at(location(LOCK_FILE, None, None))
    .with_code("lock.locked")
    .with_hint(
        "run the command without --locked in a terminal, check the change and commit lunar.lock, then run it again",
    )
}

/// Why `from` is not a declarer ([`FROM_PROJECT`], `vendor:<id>` or
/// `addon:<normalized url>`); `None` when it is one.
fn from_problem(from: &str) -> Option<String> {
    if from == FROM_PROJECT {
        return None;
    }
    if let Some(id) = from.strip_prefix("vendor:") {
        return (!crate::build::vendor_manifest::is_vendor_id(id))
            .then(|| format!("vendor ID {id:?} is not valid"));
    }
    if let Some(url) = from.strip_prefix("addon:") {
        return trust::parse_normalized(url)
            .err()
            .map(|reason| format!("addon URL {reason}"));
    }
    Some("expected \"project\", \"vendor:<id>\" or \"addon:<url>\"".to_string())
}

const HEADER: &str = concat!(
    "# ",
    crate::generated_marker!("run a lunar fetch or lock command to regenerate"),
    "\n"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub version: u32,
    /// The lunar this project is pinned to; `None` until `lunar lock
    /// --tool` writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lunar: Option<LockedTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ak3: Option<LockedAk3>,
    #[serde(default, rename = "source", skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<LockedSource>,
    #[serde(default, rename = "toolchain", skip_serializing_if = "Vec::is_empty")]
    pub toolchains: Vec<LockedToolchain>,
    #[serde(default, rename = "external", skip_serializing_if = "Vec::is_empty")]
    pub externals: Vec<LockedExternal>,
    #[serde(default, rename = "vendor", skip_serializing_if = "Vec::is_empty")]
    pub vendors: Vec<LockedVendor>,
    /// The module groups of the vendors locked per KMI branch, read from
    /// their locked commits by `lunar vendor lock`.
    #[serde(default, rename = "group", skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<LockedGroup>,
    /// The device data repositories of lunar.toml `devices`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<LockedDevices>,
    /// The plugins that the vendors declare in vendor.toml `plugins`. The
    /// project's own plugins are not locked.
    #[serde(default, rename = "plugin", skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<LockedPlugin>,
}

/// A plugin that a vendor declares, read from its locked commit and run
/// with the permission recorded here, which trust.toml caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedPlugin {
    pub name: String,
    /// `vendor:<id>`, the vendor whose vendor.toml declares it.
    pub from: String,
    /// The plugin directory in the vendor repository.
    pub path: String,
    /// The locked commit of the vendor.
    pub commit: String,
    /// The permission of its plugin.toml at that commit.
    pub permission: Permission,
    /// The vendor IDs of other repositories that the plugin may act on,
    /// sorted; written only when not empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    /// `hooks` of its plugin.toml at that commit; written only when not
    /// empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<lunar_plugin_api::Stage>,
    /// `[gates]` of its plugin.toml at that commit, so that a locked run
    /// answers the gates and codes that were reviewed; written only when
    /// plugin.toml has the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates: Option<crate::plugin::gates::Gates>,
    /// `[inspect]` of its plugin.toml at that commit, so that a locked run
    /// looks for the markers that were reviewed; written only when
    /// plugin.toml has the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspect: Option<crate::plugin::inspect_table::InspectTable>,
}

impl LockedPlugin {
    /// Whether `other` locks the same plugin: the same name, declarer,
    /// directory, commit, permission, hooks, gates and `[inspect]`.
    /// `scope` is not compared: it is checked on its own, with a
    /// direction.
    pub fn same_lock(&self, other: &LockedPlugin) -> bool {
        self.same_source(other)
            && self.hooks == other.hooks
            && self.gates == other.gates
            && self.inspect == other.inspect
    }

    /// Whether `other` locks the same plugin directory at the same commit
    /// with the same permission, whatever hooks, gates and `[inspect]` it
    /// records.
    pub fn same_source(&self, other: &LockedPlugin) -> bool {
        self.name == other.name
            && self.from == other.from
            && self.path == other.path
            && self.commit == other.commit
            && self.permission == other.permission
    }

    /// `hooks [scan] and gates {scan: unsafe (feature) [E-RUST]}`, and
    /// `[inspect]` when the row has it, as a message about a lock row
    /// shows them.
    pub fn describe_stages(&self) -> String {
        describe_stages(&self.hooks, self.gates.as_ref(), self.inspect.as_ref())
    }
}

/// [`LockedPlugin::describe_stages`] of `hooks`, `gates` and `inspect`.
pub fn describe_stages(
    hooks: &[lunar_plugin_api::Stage],
    gates: Option<&crate::plugin::gates::Gates>,
    inspect: Option<&crate::plugin::inspect_table::InspectTable>,
) -> String {
    let hooks: Vec<&str> = hooks.iter().map(|stage| stage.as_str()).collect();
    let gates = match gates {
        None => "none".to_string(),
        Some(gates) => {
            let stages: Vec<String> = crate::plugin::gates::GATED_STAGES
                .iter()
                .filter(|stage| gates.listed(**stage).is_some())
                .map(|stage| {
                    let list: Vec<String> = gates
                        .of(*stage)
                        .iter()
                        .map(|gate| {
                            format!("{} ({}) [{}]", gate.id, gate.units, gate.codes.join(", "))
                        })
                        .collect();
                    format!("{stage}: {}", list.join(", "))
                })
                .collect();
            format!("{{{}}}", stages.join("; "))
        }
    };
    let inspect = match inspect {
        None => String::new(),
        Some(table) => format!(" and [inspect] {}", table.describe()),
    };
    format!("hooks [{}] and gates {gates}{inspect}", hooks.join(", "))
}

/// The `[lunar]` table: the Cargo version and the build repository commit
/// of the lunar the project is pinned to, and with it the defaults and
/// templates compiled into it, and the repository `lunar tool install`
/// builds it from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedTool {
    pub version: String,
    pub commit: String,
    /// The build repository; lunar's own when absent (a lock written
    /// before the key existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl LockedTool {
    /// `url`, or lunar's own build repository.
    pub fn url(&self) -> &str {
        self.url.as_deref().unwrap_or(crate::tool::OFFICIAL_URL)
    }
}

/// An `external` of lunar.toml resolved to a commit (the commit a tag
/// points to, not the tag object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedExternal {
    pub id: String,
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    /// Who declared it ([`FROM_PROJECT`], `vendor:<id>` or
    /// `addon:<url>`); required (empty is an error).
    #[serde(default)]
    pub from: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedVendor {
    pub id: String,
    pub url: String,
    pub commit: String,
    /// Who declared it ([`FROM_PROJECT`], `vendor:<id>` or
    /// `addon:<url>`); required (empty is an error).
    #[serde(default)]
    pub from: String,
    /// The KMI branch of a vendor locked per KMI branch (a source
    /// repository); `None` for the `lunar` vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The ref the commit was taken from: the vendor's `ref` of lunar.toml
    /// with `branch` in place of `{branch}`. Written with `branch` only;
    /// the `lunar` vendor is locked from `refs/heads/main`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The `tag` of the vendor's entry of lunar.toml when it was locked:
    /// the commit is the one the tag peeled to. Only on a row locked at one
    /// commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

impl LockedVendor {
    /// The ref the commit was taken from, as a full ref.
    pub fn locked_ref(&self) -> String {
        self.reference
            .clone()
            .unwrap_or_else(|| format!("refs/heads/{}", crate::build::vendor::VENDOR_BRANCH))
    }

    /// The declaration of this branch vendor, if it still agrees with the lock.
    pub(crate) fn branch_declaration<'a>(
        &self,
        project: &'a ProjectConfig,
    ) -> Result<&'a VendorEntry, ConfigError> {
        if let Some(branch) = self.branch.as_deref()
            && let Some(entry) = project.vendor(&self.id)
            && self.url == entry.url
            && self.reference == entry.ref_for(branch)
        {
            return Ok(entry);
        }
        Err(vendor_lock_mismatch(format!(
            "lunar.lock locks vendor {} for a different url or ref than lunar.toml, or the vendor is no longer declared",
            vendor_name(self)
        )))
    }
}

impl LockedVendor {
    /// The declaration of this vendor locked at one commit, if lunar.toml
    /// still declares it so: an entry without `ref`. Whether its url agrees
    /// is for the callers that read the commit.
    pub fn single_declaration<'a>(
        &self,
        project: &'a ProjectConfig,
    ) -> Result<&'a VendorEntry, ConfigError> {
        match project.vendor(&self.id) {
            Some(entry) if entry.reference.is_some() => Err(vendor_lock_mismatch(format!(
                "lunar.lock locks vendor {} at one commit, but lunar.toml locks it per KMI branch (it has ref)",
                self.id
            ))),
            Some(entry) => Ok(entry),
            None => Err(vendor_lock_mismatch(format!(
                "lunar.lock locks vendor {}, which lunar.toml no longer lists",
                self.id
            ))),
        }
    }
}

pub(crate) fn vendor_lock_mismatch(message: String) -> ConfigError {
    ConfigError::new(format!("{message}. Run `lunar vendor lock`"))
        .with_at(location(LOCK_FILE, None, Some("vendor")))
        .with_code("vendor.lock_mismatch")
        .with_hint("lock the vendor repository configured in lunar.toml")
        .with_next("lunar vendor lock")
}

/// A module group of a vendor locked per KMI branch: a directory of the
/// vendor's repository with a `group.toml` at the vendor's commit for
/// `branch`. Derived from that commit by `lunar vendor lock`, like the
/// `plugin` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedGroup {
    /// The group ID, `groups/<vendor>/<path>`: the vendor's namespace and
    /// `path`.
    pub id: String,
    pub branch: String,
    /// Who builds it: `lunar` for a `group.toml` with `[msm]`, otherwise
    /// `scripts`.
    pub builder: BuiltBy,
    /// The commit of the vendor for `branch`.
    pub commit: String,
    /// `vendor:<id>`, the vendor whose repository holds the group.
    pub from: String,
    /// The group's directory in the repository.
    pub path: String,
}

impl LockedGroup {
    /// The vendor ID of `from`.
    pub fn vendor(&self) -> &str {
        self.from.strip_prefix("vendor:").unwrap_or(&self.from)
    }
}

/// Whether `id` is a module group ID of a source repository vendor:
/// `groups/` and at least two more parts, each of letters, digits, `.`,
/// `_`, `+` and `-`.
pub fn is_source_group_id(id: &str) -> bool {
    id.strip_prefix(SOURCE_GROUP_PREFIX)
        .is_some_and(|rest| rest.contains('/') && is_external_path(rest))
}

/// A device data repository (`devices` in lunar.toml) resolved to a
/// commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedDevices {
    pub url: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    /// Who declared it ([`FROM_PROJECT`], `vendor:<id>` or `addon:<url>`).
    pub from: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedAk3 {
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub content_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedSource {
    pub id: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedToolchain {
    pub component: String,
    pub version: String,
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub commit: String,
    pub subdir: String,
    pub content_sha256: String,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            version: LOCK_VERSION,
            lunar: None,
            vendors: Vec::new(),
            groups: Vec::new(),
            ak3: None,
            sources: Vec::new(),
            toolchains: Vec::new(),
            externals: Vec::new(),
            devices: Vec::new(),
            plugins: Vec::new(),
        }
    }
}

impl Lock {
    pub fn path(root: &Path) -> PathBuf {
        root.join(LOCK_FILE)
    }

    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        let path = Self::path(root);
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::new(format!("{LOCK_FILE}: cannot read: {err}"))
                .with_at(location(LOCK_FILE, None, None))
                .with_code("lock.invalid")
                .with_hint("restore a readable lunar.lock before retrying")
                .with_next("lunar toolchain list")),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let syntax = |err: toml::de::Error| {
            ConfigError::new(format!("{LOCK_FILE}: {}", err.to_string().trim_end()))
                .with_at(location(
                    LOCK_FILE,
                    crate::config::toml_error_line(text, &err),
                    None,
                ))
                .with_code("lock.invalid")
                .with_hint("restore a valid lunar.lock from version control and retry")
                .with_next("lunar toolchain list")
        };
        // The version alone first: a lock of another version is not
        // decoded further, so that what changed between versions never
        // shows as a decoding error.
        let header: VersionOnly = toml::from_str(text).map_err(syntax)?;
        let version = header.version.as_ref().and_then(toml::Value::as_integer);
        if version != Some(i64::from(LOCK_VERSION)) {
            return Err(version_error(version));
        }
        let mut lock: Lock = toml::from_str(text).map_err(syntax)?;
        lock.validate()?;
        lock.sort();
        Ok(lock)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        let from = |kind: &str, id: &str, from: &str, problems: &mut Vec<String>| {
            if from.is_empty() {
                problems.push(format!("{LOCK_FILE}: {kind} {id}: missing from"));
            } else if let Some(reason) = from_problem(from) {
                problems.push(format!(
                    "{LOCK_FILE}: {kind} {id}: unknown from {from:?} ({reason})"
                ));
            }
        };
        let url = |what: String, url: &str, problems: &mut Vec<String>| {
            if let Err(reason) = trust::normalize(url) {
                problems.push(format!("{LOCK_FILE}: {what}: url {url:?} {reason}"));
            }
        };
        if self.version != LOCK_VERSION {
            problems.push(format!(
                "{LOCK_FILE}: unsupported version {} (this lunar reads and writes version \
                 {LOCK_VERSION})",
                self.version
            ));
        }
        if let Some(tool) = &self.lunar {
            if !is_hex(&tool.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: lunar: invalid commit {:?}",
                    tool.commit
                ));
            }
            if tool.version.is_empty() {
                problems.push(format!("{LOCK_FILE}: lunar: empty version"));
            }
            if let Some(url) = &tool.url
                && let Err(reason) = trust::normalize(url)
            {
                problems.push(format!("{LOCK_FILE}: lunar: url {url:?} {reason}"));
            }
        }
        // A ref is shown in the lock's changes and notes: no character
        // there may drive the terminal.
        let refs = self
            .externals
            .iter()
            .map(|e| (format!("external {}", e.id), &e.reference))
            .chain(
                self.devices
                    .iter()
                    .map(|d| (format!("devices {}", d.url), &d.reference)),
            )
            .chain(self.ak3.iter().map(|a| ("ak3".to_string(), &a.reference)))
            .chain(self.vendors.iter().filter_map(|v| {
                v.reference
                    .as_ref()
                    .map(|reference| (format!("vendor {}", v.id), reference))
            }))
            .chain(
                self.sources
                    .iter()
                    .map(|s| (format!("source {}", s.id), &s.reference)),
            )
            .chain(
                self.toolchains
                    .iter()
                    .map(|t| (format!("toolchain {}", t.component), &t.reference)),
            );
        for (what, reference) in refs {
            if reference.chars().any(char::is_control) {
                problems.push(format!(
                    "{LOCK_FILE}: {what}: ref {reference:?} has a control character"
                ));
            }
        }
        for vendor in &self.vendors {
            let name = vendor_name(vendor);
            if !is_hex(&vendor.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: vendor {name}: invalid commit {:?}",
                    vendor.commit
                ));
            }
            from("vendor", &name, &vendor.from, &mut problems);
            url(format!("vendor {name}"), &vendor.url, &mut problems);
            if self
                .vendors
                .iter()
                .filter(|v| v.id == vendor.id && v.branch == vendor.branch)
                .count()
                > 1
            {
                problems.push(format!(
                    "{LOCK_FILE}: vendor {name} is locked more than once"
                ));
            }
            problems.extend(self.vendor_branch_problems(vendor, &name));
            if let Some(tag) = &vendor.tag {
                if vendor.branch.is_some() {
                    problems.push(format!(
                        "{LOCK_FILE}: vendor {name}: a vendor locked per KMI branch has no tag"
                    ));
                } else if !crate::index::format::is_tag(tag) {
                    problems.push(format!(
                        "{LOCK_FILE}: vendor {name}: tag {tag:?} is not a tag name"
                    ));
                }
            }
            if vendor.branch.is_none()
                && self
                    .vendors
                    .iter()
                    .any(|v| v.id == vendor.id && v.branch.is_some())
            {
                problems.push(format!(
                    "{LOCK_FILE}: vendor {name} is locked both at one commit and per KMI branch; a vendor is locked one way, as its entry of lunar.toml says"
                ));
            }
        }
        problems.extend(self.group_problems());
        if let Some(ak3) = &self.ak3 {
            url("ak3".to_string(), &ak3.repo, &mut problems);
            if !is_hex(&ak3.commit, 40) {
                problems.push(format!("{LOCK_FILE}: ak3: invalid commit {:?}", ak3.commit));
            }
            if !is_hex(&ak3.content_sha256, 64) {
                problems.push(format!(
                    "{LOCK_FILE}: ak3: invalid content_sha256 {:?}",
                    ak3.content_sha256
                ));
            }
        }
        for source in &self.sources {
            if !is_hex(&source.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: source {} {}: invalid commit {:?}",
                    source.id, source.reference, source.commit
                ));
            }
        }
        for tc in &self.toolchains {
            url(
                format!("toolchain {}", tc.component),
                &tc.repo,
                &mut problems,
            );
            if !is_hex(&tc.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: toolchain {}: invalid commit {:?}",
                    tc.component, tc.commit
                ));
            }
            if !is_hex(&tc.content_sha256, 64) {
                problems.push(format!(
                    "{LOCK_FILE}: toolchain {}: invalid content_sha256 {:?}",
                    tc.component, tc.content_sha256
                ));
            }
        }
        for external in &self.externals {
            if !is_hex(&external.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: external {}: invalid commit {:?}",
                    external.id, external.commit
                ));
            }
            from("external", &external.id, &external.from, &mut problems);
            url(
                format!("external {}", external.id),
                &external.url,
                &mut problems,
            );
            if self
                .externals
                .iter()
                .filter(|e| e.id == external.id)
                .count()
                > 1
            {
                problems.push(format!(
                    "{LOCK_FILE}: external {} is locked more than once",
                    external.id
                ));
            }
        }
        for (index, devices) in self.devices.iter().enumerate() {
            let what = format!("devices {}", devices.url);
            if !is_hex(&devices.commit, 40) {
                problems.push(format!(
                    "{LOCK_FILE}: {what}: invalid commit {:?}",
                    devices.commit
                ));
            }
            if let Some(reason) = from_problem(&devices.from) {
                problems.push(format!(
                    "{LOCK_FILE}: {what}: unknown from {:?} ({reason})",
                    devices.from
                ));
            }
            url(what.clone(), &devices.url, &mut problems);
            let key = trust::normalize(&devices.url).ok();
            if key.is_some()
                && self.devices[..index]
                    .iter()
                    .any(|d| trust::normalize(&d.url).ok() == key)
            {
                problems.push(format!("{LOCK_FILE}: {what} is locked more than once"));
            }
        }
        problems.extend(self.plugin_problems());
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::many(problems)
                .with_at(location(LOCK_FILE, None, None))
                .with_code("lock.invalid")
                .with_hint("restore a valid lunar.lock from version control and retry")
                .with_next("lunar toolchain list"))
        }
    }

    /// The problems of the KMI branch of a vendor entry: a vendor locked
    /// at one commit (the `lunar` vendor, a vendor without features) has
    /// neither `branch` nor `ref`; a vendor locked per KMI branch has both,
    /// a KMI branch name and a full branch ref.
    fn vendor_branch_problems(&self, vendor: &LockedVendor, name: &str) -> Vec<String> {
        let mut problems = Vec::new();
        let what = format!("{LOCK_FILE}: vendor {name}");
        match (&vendor.branch, &vendor.reference) {
            (None, None) => {}
            _ if vendor.id == LUNAR_VENDOR => problems.push(format!(
                "{what}: the {LUNAR_VENDOR} vendor is locked at its main branch, without branch or ref"
            )),
            (Some(branch), Some(reference)) => {
                if !crate::config::is_identifier(branch) {
                    problems.push(format!("{what}: branch {branch:?} is not a KMI branch name"));
                }
                if !is_branch_ref(reference) || reference.contains(['{', '}']) {
                    problems.push(format!(
                        "{what}: ref {reference:?} must be a branch ref (refs/heads/...)"
                    ));
                }
            }
            _ => problems.push(format!("{what}: branch and ref are written together")),
        }
        problems
    }

    /// The problems of the `group` table: each entry names a valid group
    /// once per KMI branch, comes from a vendor of this lock locked for that
    /// branch at the same commit, from a relative directory, built by
    /// `lunar` or `scripts`.
    fn group_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (index, group) in self.groups.iter().enumerate() {
            let what = format!(
                "{LOCK_FILE}: group {} for {}",
                trust::display_url(&group.id),
                trust::display_url(&group.branch)
            );
            if !is_source_group_id(&group.id) {
                problems.push(format!(
                    "{what}: the ID must look like {SOURCE_GROUP_PREFIX}<vendor>/<path> (letters, digits, '.', '_', '+' and '-' in each part)"
                ));
            }
            if self.groups[..index]
                .iter()
                .any(|g| g.id == group.id && g.branch == group.branch)
            {
                problems.push(format!("{what} is locked more than once"));
            }
            if !is_external_path(&group.path) {
                problems.push(format!(
                    "{what}: path {:?} must be a relative directory of the repository",
                    trust::display_url(&group.path)
                ));
            }
            if !is_hex(&group.commit, 40) {
                problems.push(format!("{what}: invalid commit {:?}", group.commit));
            }
            let vendor = group
                .from
                .strip_prefix("vendor:")
                .and_then(|id| self.vendor_at(id, &group.branch));
            match vendor {
                None => problems.push(format!(
                    "{what}: from {:?} must be vendor:<id> of a vendor of this lock locked for {}",
                    trust::display_url(&group.from),
                    trust::display_url(&group.branch)
                )),
                Some(vendor) if vendor.commit != group.commit => problems.push(format!(
                    "{what}: commit {} is not the commit {} of vendor {}",
                    trust::display_url(&group.commit),
                    vendor.commit,
                    vendor_name(vendor)
                )),
                Some(_) => {}
            }
        }
        problems
    }

    /// The problems of the `plugin` table: each entry names a valid
    /// plugin once, comes from a vendor of this lock, at its commit, from a
    /// directory of the repository named after it.
    fn plugin_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (index, plugin) in self.plugins.iter().enumerate() {
            let what = format!("{LOCK_FILE}: plugin {}", trust::display_url(&plugin.name));
            if !crate::plugin::discover::valid_name(&plugin.name) {
                problems.push(format!(
                    "{what}: the name must match ^[a-z0-9][a-z0-9-]{{0,62}}$"
                ));
            }
            if self.plugins[..index].iter().any(|p| p.name == plugin.name) {
                problems.push(format!("{what} is locked more than once"));
            }
            // The commit of the vendor that `from` names, and what to call
            // it.
            let declarer = match plugin.from.strip_prefix("vendor:") {
                // Only a vendor locked at one commit declares plugins; a
                // vendor locked per KMI branch never does.
                Some(id)
                    if self.vendor(id).is_none() && self.vendors.iter().any(|v| v.id == id) =>
                {
                    problems.push(format!(
                        "{what}: from {:?} names a vendor locked per KMI branch, which declares no plugins",
                        trust::display_url(&plugin.from)
                    ));
                    continue;
                }
                Some(id) => self
                    .vendor(id)
                    .map(|v| (v.commit.as_str(), format!("vendor {}", v.id))),
                None => None,
            };
            match declarer {
                Some((commit, name)) if commit != plugin.commit => problems.push(format!(
                    "{what}: commit {} is not the commit {commit} of {name}",
                    trust::display_url(&plugin.commit),
                )),
                Some(_) => {}
                None => problems.push(format!(
                    "{what}: from {:?} must be vendor:<id> of a vendor of this lock",
                    trust::display_url(&plugin.from)
                )),
            }
            if !is_hex(&plugin.commit, 40) {
                problems.push(format!("{what}: invalid commit {:?}", plugin.commit));
            }
            if let Some(id) = plugin
                .scope
                .iter()
                .find(|id| !crate::build::vendor_manifest::is_vendor_id(id))
            {
                problems.push(format!(
                    "{what}: scope: vendor ID {:?} is not valid",
                    trust::display_url(id)
                ));
            } else if plugin.scope.windows(2).any(|pair| pair[0] >= pair[1]) {
                problems.push(format!(
                    "{what}: scope must list vendor IDs sorted, each once"
                ));
            }
            if !crate::plugin::vendor::valid_path(&plugin.path)
                || plugin.path.rsplit('/').next() != Some(plugin.name.as_str())
            {
                problems.push(format!(
                    "{what}: path {:?} must be a relative directory of the repository named {}",
                    trust::display_url(&plugin.path),
                    plugin.name
                ));
            }
        }
        problems
    }

    fn sort(&mut self) {
        self.plugins
            .sort_by(|a, b| (&a.name, &a.from).cmp(&(&b.name, &b.from)));
        self.vendors
            .sort_by(|a, b| (&a.id, &a.branch).cmp(&(&b.id, &b.branch)));
        self.groups
            .sort_by(|a, b| (&a.id, &a.branch).cmp(&(&b.id, &b.branch)));
        self.devices.sort_by(|a, b| a.url.cmp(&b.url));
        self.externals.sort_by(|a, b| a.id.cmp(&b.id));
        self.sources
            .sort_by(|a, b| (&a.id, &a.reference).cmp(&(&b.id, &b.reference)));
        self.toolchains.sort_by(|a, b| {
            (&a.component, &a.subdir, &a.reference, &a.repo).cmp(&(
                &b.component,
                &b.subdir,
                &b.reference,
                &b.repo,
            ))
        });
    }

    pub fn to_toml(&self) -> Result<String> {
        let mut sorted = self.clone();
        sorted.sort();
        let body = toml::to_string(&sorted).context("cannot serialize lunar.lock")?;
        lunar_style::fix(&format!("{HEADER}{body}")).context("cannot lay out lunar.lock")
    }

    /// Writes the lock; `false` when the file already has this content.
    /// A change to a source that is not one of lunar's defaults must be
    /// confirmed first (see [`trust::guard`]): by the confirmer the CLI
    /// installs in a terminal, or, without one, by trust.toml. Under
    /// `--locked` ([`set_locked`]) anything it would write is `lock.locked`.
    pub fn save(&self, root: &Path) -> Result<bool> {
        self.save_with(root, trust::confirmer().as_deref())
    }

    /// [`Lock::save`] with `confirmer` in place of the installed one.
    pub fn save_with(&self, root: &Path, confirmer: Option<&dyn trust::Confirmer>) -> Result<bool> {
        self.save_checked(root, confirmer, &trust::PluginFlags::new())
    }

    /// [`Lock::save_with`] with the flags that `lunar vendor lock` found
    /// for the plugin rows ([`trust::RowFlags`]), which the trust gate
    /// shows and confirms with the rest.
    pub fn save_checked(
        &self,
        root: &Path,
        confirmer: Option<&dyn trust::Confirmer>,
        flags: &trust::PluginFlags,
    ) -> Result<bool> {
        self.save_checked_then(
            root,
            confirmer,
            &trust::LockFlags::from(flags.clone()),
            &mut || Ok(()),
        )
    }

    /// [`Lock::save_checked`] with the flags of the plugin rows and of the
    /// rows of repositories with features ([`trust::LockFlags`]), that runs
    /// `before_write` once the trust gate let the lock pass, before the
    /// file is replaced: an error there leaves lunar.lock as it was.
    ///
    /// The `features = true` that the gate confirmed is added to trust.toml
    /// only once lunar.lock is in place, so that a lock that is not written
    /// never leaves the flag over the commits of the old one, and only
    /// while lunar.lock, read again, still locks the rows that were
    /// checked ([`trust::add_features_confirmed`]). When it cannot be added
    /// then, the error is [`trust::FeaturesNotWritten`]. A lock that stays
    /// as it is still goes through the gate when a row of a repository
    /// with features lacks the flag: a yes then writes trust.toml only.
    pub fn save_checked_then(
        &self,
        root: &Path,
        confirmer: Option<&dyn trust::Confirmer>,
        flags: &trust::LockFlags,
        before_write: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        // What lunar writes it must be able to read: a plugin entry at
        // another commit than its vendor's, say, is never written.
        self.validate()?;
        let text = self.to_toml()?;
        let path = Self::path(root);
        let existing = fs::read_to_string(&path).ok();
        let unchanged = existing.as_deref() == Some(text.as_str());
        if unchanged && !trust::lacks_features(root, self, flags)? {
            return Ok(false);
        }
        // Whatever would be written (the lock, or trust.toml for it),
        // --locked writes nothing.
        if locked() {
            return Err(locked_error(&path, existing.is_none()).into());
        }
        // An old lock that does not parse counts as empty: everything in
        // the new one is then a change.
        let old = existing
            .and_then(|text| Self::parse(&text).ok())
            .unwrap_or_default();
        let features = trust::guard(root, &old, self, confirmer, flags)?;
        if unchanged {
            trust::add_features_confirmed(root, &features, self)
                .with_context(|| format!("{LOCK_FILE} was not written"))?;
            return Ok(false);
        }
        before_write()?;
        // Created anew, so that a link planted at the staging path is not
        // followed.
        let staging = root.join(format!("{LOCK_FILE}.new"));
        trust::write_new(&staging, &text)?;
        fs::rename(&staging, &path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        #[cfg(test)]
        AFTER_RENAME.with_borrow(|hook| hook.as_ref().map(|hook| hook(&path)));
        if let Err(cause) = trust::add_features_confirmed(root, &features, self) {
            return Err(trust::FeaturesNotWritten {
                urls: features,
                cause,
            }
            .into());
        }
        Ok(true)
    }

    /// The `lock.tool_mismatch` error when `[lunar]` pins a tool other than
    /// `running`: another commit, an unknown one or a modified tree; `None`
    /// when it matches or nothing is pinned.
    pub fn tool_mismatch(&self, running: &Identity) -> Option<ConfigError> {
        let pinned = self.lunar.as_ref()?;
        if !running.dirty
            && running.commit.as_deref() == Some(pinned.commit.as_str())
            && running.version == pinned.version
        {
            return None;
        }
        Some(
            ConfigError::new(format!(
                "{LOCK_FILE} [lunar]: this lunar is {} at {}, the lock pins {} at {}; \
                 the defaults and templates compiled into lunar may differ",
                running.version,
                running.describe(),
                pinned.version,
                pinned.commit
            ))
            .with_at(location(LOCK_FILE, None, Some("lunar")))
            .with_code("lock.tool_mismatch")
            .with_hint(format!(
                "run `lunar tool install` to build the pinned lunar ({} at {}) into the project, \
                 after which this lunar hands each command over to it{}; or run `lunar lock \
                 --tool` to pin this lunar; --allow-tool-mismatch goes ahead with a warning",
                pinned.url(),
                pinned.commit,
                if trust::is_default("tool", pinned.url()) {
                    ""
                } else {
                    " (a build repository other than lunar's own: a fork, which then runs every \
                     command of this project, so check it first)"
                }
            ))
            .with_next("lunar tool install")
            .with_next("lunar lock --tool"),
        )
    }

    /// Pins `running`, built from the repository `url`, in `[lunar]`;
    /// refuses a tool of an unknown commit or a modified tree, which no
    /// commit describes.
    pub fn set_tool(&mut self, running: &Identity, url: &str) -> Result<(), ConfigError> {
        match (&running.commit, running.dirty) {
            (Some(commit), false) => {
                self.lunar = Some(LockedTool {
                    version: running.version.clone(),
                    commit: commit.clone(),
                    url: Some(url.to_string()),
                });
                Ok(())
            }
            _ => Err(ConfigError::new(format!(
                "cannot pin lunar {} at {}: only a lunar built from a clean commit of the build \
                 repository can be pinned",
                running.version,
                running.describe()
            ))
            .with_code("lock.tool_unpinnable")
            .with_hint(
                "commit or discard the changes to the tool in the build repository, rebuild lunar and retry",
            )
            .with_next("git status")),
        }
    }

    /// The rows of vendors locked at one commit from the normalized URL
    /// `normalized`.
    pub fn rows_at<'a>(&'a self, normalized: &'a str) -> impl Iterator<Item = &'a LockedVendor> {
        self.vendors.iter().filter(move |row| {
            row.branch.is_none() && trust::normalize(&row.url).is_ok_and(|url| url == normalized)
        })
    }

    /// The vendor `id` locked at one commit, such as the `lunar` vendor;
    /// see [`Lock::vendor_at`] for a vendor locked per KMI branch.
    pub fn vendor(&self, id: &str) -> Option<&LockedVendor> {
        self.vendors
            .iter()
            .find(|v| v.id == id && v.branch.is_none())
    }

    /// The vendor `id` locked for the KMI branch `branch`.
    pub fn vendor_at(&self, id: &str, branch: &str) -> Option<&LockedVendor> {
        self.vendors
            .iter()
            .find(|v| v.id == id && v.branch.as_deref() == Some(branch))
    }

    /// The module groups locked for the KMI branch `branch`.
    pub fn groups_for<'a>(&'a self, branch: &'a str) -> impl Iterator<Item = &'a LockedGroup> {
        self.groups.iter().filter(move |g| g.branch == branch)
    }

    /// Locks `entry`, replacing the entry of the same vendor ID and branch.
    /// An entry locked at one commit first drops every row of the vendor
    /// locked per KMI branch, with their groups: a vendor is locked one
    /// way.
    pub fn set_vendor(&mut self, entry: LockedVendor) {
        if entry.branch.is_none() {
            let from = format!("vendor:{}", entry.id);
            self.vendors
                .retain(|v| v.id != entry.id || v.branch.is_none());
            self.groups.retain(|g| g.from != from);
        }
        match self
            .vendors
            .iter_mut()
            .find(|v| v.id == entry.id && v.branch == entry.branch)
        {
            Some(existing) => *existing = entry,
            None => self.vendors.push(entry),
        }
        self.sort();
    }

    /// Replaces the entries of the vendor `id` locked per KMI branch with
    /// `entries`, and the groups of that vendor with `groups`. The vendor's
    /// row locked at one commit goes too, with its plugins: a vendor is
    /// locked one way.
    pub fn set_branch_vendor(
        &mut self,
        id: &str,
        entries: Vec<LockedVendor>,
        groups: Vec<LockedGroup>,
    ) {
        let from = format!("vendor:{id}");
        self.vendors.retain(|v| v.id != id);
        self.plugins.retain(|p| p.from != from);
        self.vendors.extend(entries);
        self.groups.retain(|g| g.from != from);
        self.groups.extend(groups);
        self.sort();
    }

    /// Drops the vendors whose ID `keep` does not accept, with their groups
    /// and plugins; the IDs dropped, each once.
    pub fn retain_vendors(&mut self, keep: impl Fn(&str) -> bool) -> Vec<String> {
        let mut dropped: Vec<String> = self
            .vendors
            .iter()
            .filter(|v| !keep(&v.id))
            .map(|v| v.id.clone())
            .collect();
        dropped.dedup();
        self.vendors.retain(|v| keep(&v.id));
        let gone = |from: &str| {
            from.strip_prefix("vendor:")
                .is_some_and(|id| dropped.iter().any(|d| d == id))
        };
        self.groups.retain(|g| !gone(&g.from));
        self.plugins.retain(|p| !gone(&p.from));
        dropped
    }

    /// The locked plugin `name`.
    pub fn plugin(&self, name: &str) -> Option<&LockedPlugin> {
        self.plugins.iter().find(|p| p.name == name)
    }

    /// Replaces the plugins that `from` (`vendor:<id>`) declares with
    /// `entries`.
    pub fn set_plugins(&mut self, from: &str, entries: Vec<LockedPlugin>) {
        self.plugins.retain(|p| p.from != from);
        self.plugins.extend(entries);
        self.sort();
    }

    pub fn set_ak3(&mut self, entry: LockedAk3) {
        self.ak3 = Some(entry);
    }

    pub fn source(&self, id: &str, reference: &str) -> Option<&LockedSource> {
        self.sources
            .iter()
            .find(|s| s.id == id && s.reference == reference)
    }

    pub fn set_source(&mut self, entry: LockedSource) {
        match self
            .sources
            .iter_mut()
            .find(|s| s.id == entry.id && s.reference == entry.reference)
        {
            Some(existing) => *existing = entry,
            None => self.sources.push(entry),
        }
        self.sort();
    }

    pub fn external(&self, id: &str) -> Option<&LockedExternal> {
        self.externals.iter().find(|e| e.id == id)
    }

    pub fn set_external(&mut self, entry: LockedExternal) {
        match self.externals.iter_mut().find(|e| e.id == entry.id) {
            Some(existing) => *existing = entry,
            None => self.externals.push(entry),
        }
        self.sort();
    }

    /// The locked entry of the device data repository `url` (compared
    /// normalized).
    pub fn devices_entry(&self, url: &str) -> Option<&LockedDevices> {
        let key = trust::normalize(url).ok()?;
        self.devices
            .iter()
            .find(|d| trust::normalize(&d.url).ok().as_deref() == Some(key.as_str()))
    }

    /// Replaces the `devices` table with `entries`.
    pub fn set_devices(&mut self, entries: Vec<LockedDevices>) {
        self.devices = entries;
        self.sort();
    }

    pub fn toolchain(
        &self,
        component: &str,
        repo: &str,
        reference: &str,
        subdir: &str,
    ) -> Option<&LockedToolchain> {
        self.toolchains.iter().find(|t| {
            t.component == component
                && t.repo == repo
                && t.reference == reference
                && t.subdir == subdir
        })
    }

    pub fn set_toolchain(&mut self, entry: LockedToolchain) {
        match self.toolchains.iter_mut().find(|t| {
            t.component == entry.component
                && t.repo == entry.repo
                && t.reference == entry.reference
                && t.subdir == entry.subdir
        }) {
            Some(existing) => *existing = entry,
            None => self.toolchains.push(entry),
        }
        self.sort();
    }
}

/// How messages name a vendor entry: `qcom@android14-6.1` for a vendor
/// locked per KMI branch, the ID otherwise.
pub fn vendor_name(vendor: &LockedVendor) -> String {
    match &vendor.branch {
        Some(branch) => format!("{}@{branch}", vendor.id),
        None => vendor.id.clone(),
    }
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// The part of lunar.lock that [`Lock::parse`] reads first.
#[derive(Deserialize)]
struct VersionOnly {
    #[serde(default)]
    version: Option<toml::Value>,
}

/// The `lock.invalid` error for a lock whose version is `version` (`None`:
/// no integer version), not [`LOCK_VERSION`].
fn version_error(version: Option<i64>) -> ConfigError {
    let shown = version.map_or_else(|| "missing".to_string(), |v| v.to_string());
    let (message, hint) = match version {
        Some(3) => (
            format!("{LOCK_FILE} is version 3; this lunar reads version {LOCK_VERSION} only"),
            VERSION_3_HINT,
        ),
        Some(1 | 2) => (
            format!("{LOCK_FILE} is version {shown}; this lunar reads version {LOCK_VERSION} only"),
            VERSION_1_2_HINT,
        ),
        _ => (
            format!(
                "{LOCK_FILE}: unsupported version {shown} (this lunar reads and writes version {LOCK_VERSION})"
            ),
            "restore a valid lunar.lock from version control and retry",
        ),
    };
    ConfigError::new(message)
        .with_at(location(LOCK_FILE, None, Some("version")))
        .with_code("lock.invalid")
        .with_hint(hint)
        .with_next("lunar toolchain list")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";
    const SHA_B: &str = "4649614b4030ad825f2e94401d04526651f44e88";
    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn toolchain(component: &str, subdir: &str) -> LockedToolchain {
        LockedToolchain {
            component: component.to_string(),
            version: String::new(),
            repo: "https://example.com/r".to_string(),
            reference: "main-kernel-build-2023".to_string(),
            commit: SHA_A.to_string(),
            subdir: subdir.to_string(),
            content_sha256: HASH.to_string(),
        }
    }

    #[test]
    fn a_syntax_error_names_its_line() {
        let err = Lock::parse("version = 4\n\n[lunar\n").unwrap_err();
        assert_eq!(
            err.details.at_ref().map(String::as_str),
            Some("lunar.lock:3")
        );
    }

    fn sample() -> Lock {
        let mut lock = Lock::default();
        lock.set_toolchain(toolchain("kernel-build-tools", "linux-x86"));
        lock.set_toolchain(LockedToolchain {
            version: "r487747c".to_string(),
            ..toolchain("clang", "clang-r487747c")
        });
        lock.set_source(LockedSource {
            id: "android14-6.1".to_string(),
            reference: "refs/tags/android14-6.1-2025-06_r17".to_string(),
            commit: SHA_B.to_string(),
        });
        lock.set_vendor(LockedVendor {
            id: "lunar".to_string(),
            url: "git@example.com:org/vendor.git".to_string(),
            commit: SHA_A.to_string(),
            from: FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: None,
        });
        lock.set_ak3(LockedAk3 {
            repo: "https://example.com/ak3".to_string(),
            reference: "master".to_string(),
            commit: SHA_B.to_string(),
            content_sha256: HASH.to_string(),
        });
        lock
    }

    #[test]
    fn round_trip_and_deterministic_output() {
        let lock = sample();
        let text = lock.to_toml().unwrap();
        assert!(text.starts_with("# @generated by lunar. Do not edit; run a lunar fetch or lock command to regenerate.\nversion = 4\n"));
        assert!(text.contains(&format!(
            "vendor = [\n  {{\n    commit = \"{SHA_A}\",\n    from = \"project\",\n    id = \"lunar\",\n    url = \"git@example.com:org/vendor.git\",\n  }},\n]\n"
        )));
        assert!(text.contains(&format!(
            "[ak3]\ncommit = \"{SHA_B}\"\ncontent_sha256 = \"{HASH}\"\nref = \"master\"\nrepo = \"https://example.com/ak3\"\n"
        )));
        assert!(text.find("vendor = [") < text.find("[ak3]"));
        assert!(text.find("source = [") < text.find("vendor = ["));
        assert!(text.find("toolchain = [") < text.find("vendor = ["));
        assert!(text.contains(&format!(
            "source = [\n  {{\n    commit = \"{SHA_B}\",\n    id = \"android14-6.1\",\n    ref = \"refs/tags/android14-6.1-2025-06_r17\",\n  }},\n]\n"
        )));
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        assert_eq!(Lock::parse(&text).unwrap().to_toml().unwrap(), text);

        let mut shuffled = Lock::default();
        for entry in lock.toolchains.iter().rev() {
            shuffled.toolchains.push(entry.clone());
        }
        shuffled.sources = lock.sources.clone();
        shuffled.vendors = lock.vendors.clone();
        shuffled.ak3 = lock.ak3.clone();
        assert_eq!(shuffled.to_toml().unwrap(), text);
        assert!(
            text.find("component = \"clang\"") < text.find("component = \"kernel-build-tools\"")
        );
    }

    #[test]
    fn set_replaces_entries_with_the_same_key() {
        let mut lock = sample();
        lock.set_toolchain(LockedToolchain {
            commit: SHA_B.to_string(),
            ..toolchain("kernel-build-tools", "linux-x86")
        });
        assert_eq!(lock.toolchains.len(), 2);
        let found = lock
            .toolchain(
                "kernel-build-tools",
                "https://example.com/r",
                "main-kernel-build-2023",
                "linux-x86",
            )
            .unwrap();
        assert_eq!(found.commit, SHA_B);
        assert!(lock.source("android14-6.1", "refs/tags/other").is_none());
    }

    #[test]
    fn externals_round_trip_sorted_by_id() {
        let mut lock = sample();
        for id in ["wlan-platform", "qcom-msm-6.1"] {
            lock.set_external(LockedExternal {
                id: id.to_string(),
                url: "https://example.com/x.git".to_string(),
                reference: "refs/heads/main".to_string(),
                commit: SHA_A.to_string(),
                from: FROM_PROJECT.to_string(),
            });
        }
        let text = lock.to_toml().unwrap();
        assert!(text.find("id = \"qcom-msm-6.1\"") < text.find("id = \"wlan-platform\""));
        assert!(text.contains(&format!(
            "external = [\n  {{\n    commit = \"{SHA_A}\",\n    from = \"project\",\n    id = \"qcom-msm-6.1\",\n"
        )));
        let parsed = Lock::parse(&text).unwrap();
        assert_eq!(parsed, lock);
        assert_eq!(parsed.external("wlan-platform").unwrap().commit, SHA_A);
        let bad = "version = 4\n[[external]]\nid = \"a\"\nurl = \"u\"\nref = \"r\"\ncommit = \"x\"\nfrom = \"project\"\n";
        let err = Lock::parse(bad).unwrap_err().to_string();
        assert!(err.contains("external a: invalid commit"), "{err}");
    }

    #[test]
    fn set_vendor_replaces_the_entry_of_its_id() {
        let mut lock = sample();
        lock.set_vendor(LockedVendor {
            id: "lunar".to_string(),
            url: "u".to_string(),
            commit: SHA_B.to_string(),
            from: FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: None,
        });
        assert_eq!(lock.vendors.len(), 1);
        assert_eq!(lock.vendor("lunar").unwrap().commit, SHA_B);
        assert!(lock.vendor("other").is_none());
    }

    /// A lock with the lunar vendor, the vendor `qcom` locked for one KMI
    /// branch and its module group; `edit` changes the text.
    fn v4(edit: &dyn Fn(String) -> String) -> Result<Lock, ConfigError> {
        let text = format!(
            "version = 4\n\
             vendor = [\n\
             {{ id = \"lunar\", url = \"https://example.com/v\", commit = \"{SHA_A}\", from = \"project\" }},\n\
             {{ id = \"qcom\", url = \"https://example.com/q\", commit = \"{SHA_B}\", from = \"project\", branch = \"android14-6.1\", ref = \"refs/heads/lunar/android14-6.1\" }},\n\
             ]\n\
             group = [\n\
             {{ id = \"groups/acme/chip-alpha\", branch = \"android14-6.1\", builder = \"scripts\", commit = \"{SHA_B}\", from = \"vendor:qcom\", path = \"chip-alpha\" }},\n\
             ]\n"
        );
        Lock::parse(&edit(text))
    }

    #[test]
    fn a_vendor_is_locked_one_way_and_locking_one_way_drops_the_other() {
        // A row without branch is a vendor locked at one commit, for any ID.
        let single = format!(
            "{{ id = \"tools\", url = \"https://example.com/t\", commit = \"{SHA_A}\", from = \"project\" }},\n]\ngroup"
        );
        let lock = v4(&|t| t.replacen("]\ngroup", &single, 1)).unwrap();
        assert_eq!(lock.vendor("tools").unwrap().commit, SHA_A);
        // One ID locked both ways is invalid.
        let mixed = format!(
            "{{ id = \"qcom\", url = \"https://example.com/q\", commit = \"{SHA_A}\", from = \"project\" }},\n]\ngroup"
        );
        let err = v4(&|t| t.replacen("]\ngroup", &mixed, 1)).unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        assert!(
            err.problems
                .iter()
                .any(|p| p.contains("vendor qcom is locked both at one commit and per KMI branch")),
            "{err:?}"
        );
        // Locking qcom at one commit drops its rows per KMI branch and their
        // groups; locking it per KMI branch again drops that row and its
        // plugins.
        let mut lock = v4(&|t| t).unwrap();
        let row = |branch: Option<&str>| LockedVendor {
            id: "qcom".to_string(),
            url: "https://example.com/q".to_string(),
            commit: SHA_A.to_string(),
            from: FROM_PROJECT.to_string(),
            branch: branch.map(str::to_string),
            reference: branch.map(|b| format!("refs/heads/lunar/{b}")),
            tag: None,
        };
        lock.set_vendor(row(None));
        lock.set_plugins(
            "vendor:qcom",
            vec![LockedPlugin {
                name: "extra".to_string(),
                from: "vendor:qcom".to_string(),
                path: "tools/extra".to_string(),
                commit: SHA_A.to_string(),
                permission: crate::plugin::Permission::Sandbox,
                scope: Vec::new(),
                hooks: Vec::new(),
                gates: None,
                inspect: None,
            }],
        );
        let qcom: Vec<_> = lock.vendors.iter().filter(|v| v.id == "qcom").collect();
        assert_eq!(qcom.len(), 1);
        assert_eq!(qcom[0].branch, None);
        assert!(lock.groups.is_empty());
        lock.validate().unwrap();
        lock.set_branch_vendor("qcom", vec![row(Some("android14-6.1"))], Vec::new());
        assert!(lock.vendor("qcom").is_none());
        assert!(lock.plugin("extra").is_none());
        lock.validate().unwrap();
    }

    #[test]
    fn a_lock_without_tags_is_written_byte_for_byte_as_before() {
        // The fixture project's lock: sources, toolchains, externals,
        // vendors at one commit and per KMI branch, groups and ak3, none
        // with a tag.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/project")
            .join(LOCK_FILE);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("tag ="), "{text}");
        let lock = Lock::parse(&text).unwrap();
        assert!(lock.vendors.iter().any(|v| v.branch.is_some()));
        assert!(lock.vendors.iter().all(|v| v.tag.is_none()));
        assert_eq!(lock.to_toml().unwrap(), text);
    }

    #[test]
    fn a_lock_with_branch_vendors_and_groups_round_trips() {
        let lock = v4(&|t| t).unwrap();
        assert_eq!(lock.vendor("lunar").unwrap().commit, SHA_A);
        assert!(lock.vendor("qcom").is_none());
        assert_eq!(
            lock.vendor_at("qcom", "android14-6.1").unwrap().commit,
            SHA_B
        );
        let groups: Vec<_> = lock.groups_for("android14-6.1").collect();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].builder, BuiltBy::Scripts);
        assert_eq!(groups[0].vendor(), "qcom");
        let text = lock.to_toml().unwrap();
        assert!(
            text.contains(
                "\ngroup = [\n  {\n    branch = \"android14-6.1\",\n    builder = \"scripts\",\n"
            ),
            "{text}"
        );
        assert!(text.contains("    from = \"project\",\n    id = \"qcom\",\n    ref = \"refs/heads/lunar/android14-6.1\",\n"), "{text}");
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        assert_eq!(lunar_style::fix(&text).unwrap(), text);
    }

    #[test]
    fn locked_branch_refs_cannot_be_revision_expressions() {
        let err = v4(&|text| {
            text.replace(
                "refs/heads/lunar/android14-6.1",
                "refs/heads/lunar/android14-6.1^0",
            )
        })
        .unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        assert!(err.to_string().contains("must be a branch ref"));
    }

    #[test]
    fn a_tag_is_on_a_single_commit_row_only_and_left_out_without_one() {
        let tagged = v4(&|t| {
            t.replacen(
                "from = \"project\" },",
                "from = \"project\", tag = \"v1.0.0\" },",
                1,
            )
        })
        .unwrap();
        assert_eq!(
            tagged.vendor("lunar").unwrap().tag.as_deref(),
            Some("v1.0.0")
        );
        let text = tagged.to_toml().unwrap();
        assert!(text.contains("tag = \"v1.0.0\""), "{text}");
        assert_eq!(Lock::parse(&text).unwrap().vendors, tagged.vendors);
        // Without a tag the row is written as before.
        let plain = v4(&|t| t).unwrap();
        assert!(!plain.to_toml().unwrap().contains("tag"));
        let err = v4(&|t| {
            t.replace(
                "ref = \"refs/heads/lunar/android14-6.1\" }",
                "ref = \"refs/heads/lunar/android14-6.1\", tag = \"v1\" }",
            )
        })
        .unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        assert!(
            err.to_string()
                .contains("vendor qcom@android14-6.1: a vendor locked per KMI branch has no tag"),
            "{err}"
        );
        let err = v4(&|t| {
            t.replacen(
                "from = \"project\" },",
                "from = \"project\", tag = \"v{1}\" },",
                1,
            )
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("tag \"v{1}\" is not a tag name"),
            "{err}"
        );
    }

    #[test]
    fn each_rule_of_branch_vendors_and_groups_is_lock_invalid() {
        let cases: [(&dyn Fn(String) -> String, &str); 9] = [
            (
                &|t| t.replace(", ref = \"refs/heads/lunar/android14-6.1\"", ""),
                "branch and ref are written together",
            ),
            (
                &|t| {
                    t.replace(
                        "ref = \"refs/heads/lunar/android14-6.1\"",
                        "ref = \"refs/tags/x\"",
                    )
                },
                "must be a branch ref",
            ),
            (
                &|t| {
                    t.replace(
                        "from = \"project\" }",
                        "from = \"project\", branch = \"b\", ref = \"refs/heads/b\" }",
                    )
                },
                "the lunar vendor is locked at its main branch",
            ),
            (
                &|t| t.replace("groups/acme/chip-alpha", "groups/soc"),
                "must look like groups/<vendor>/<path>",
            ),
            (
                &|t| t.replace("path = \"chip-alpha\"", "path = \"../x\""),
                "must be a relative directory",
            ),
            (
                &|t| t.replace("from = \"vendor:qcom\"", "from = \"vendor:lunar\""),
                "must be vendor:<id> of a vendor of this lock locked for android14-6.1",
            ),
            (
                &|t| {
                    t.replace(
                        &format!("builder = \"scripts\", commit = \"{SHA_B}\""),
                        "builder = \"scripts\", commit = \"abc\"",
                    )
                },
                "invalid commit",
            ),
            (
                &|t| {
                    t.replacen(
                        &format!("commit = \"{SHA_B}\", from = \"vendor"),
                        &format!("commit = \"{SHA_A}\", from = \"vendor"),
                        1,
                    )
                },
                "is not the commit",
            ),
            (
                &|t| {
                    t.replace("path = \"chip-alpha\" },\n]", "path = \"chip-alpha\" },\n{ id = \"groups/acme/chip-alpha\", branch = \"android14-6.1\", builder = \"lunar\", commit = \"x\", from = \"vendor:qcom\", path = \"x\" },\n]")
                },
                "locked more than once",
            ),
        ];
        for (index, (edit, expected)) in cases.into_iter().enumerate() {
            let err = v4(edit).expect_err(&format!("case {index}"));
            assert_eq!(
                err.details.code,
                Some("lock.invalid"),
                "case {index}: {err}"
            );
            assert!(err.to_string().contains(expected), "case {index}: {err}");
        }
    }

    #[test]
    fn the_soc_group_id_of_oplus_is_a_valid_group_id() {
        assert!(is_source_group_id("groups/acme/chip-alpha"));
        assert!(is_source_group_id("groups/example/touch-auth/pad"));
        assert!(!is_source_group_id("groups/oplus"));
        assert!(!crate::config::is_feature_id("groups/acme/chip-alpha"));
    }

    #[test]
    fn plugins_come_from_the_lunar_vendor_only() {
        let edit = |t: String| {
            format!(
                "{t}plugin = [\n{{ name = \"p\", commit = \"{SHA_B}\", from = \"vendor:qcom\", path = \"p\", permission = \"none\" }},\n]\n"
            )
        };
        let err = v4(&edit).unwrap_err();
        assert!(
            err.to_string()
                .contains("names a vendor locked per KMI branch"),
            "{err}"
        );
    }

    #[test]
    fn invalid_locks_are_rejected() {
        assert!(Lock::parse("version = 4\n").is_ok());
        assert!(Lock::parse("version = 5\n").is_err());
        assert!(Lock::parse("version = 0\n").is_err());
        assert!(Lock::parse("version = 4\nextra = 1\n").is_err());
        let bad_vendor = "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"r\"\ncommit = \"abc\"\n";
        let err = Lock::parse(bad_vendor).unwrap_err().to_string();
        assert!(err.contains("vendor lunar: invalid commit"), "{err}");
        let twice = format!(
            "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"r\"\ncommit = \"{SHA_A}\"\n[[vendor]]\nid = \"lunar\"\nurl = \"r\"\ncommit = \"{SHA_B}\"\n"
        );
        let err = Lock::parse(&twice).unwrap_err().to_string();
        assert!(
            err.contains("vendor lunar is locked more than once"),
            "{err}"
        );
        let bad_ak3 = "version = 4\n[ak3]\nrepo = \"r\"\nref = \"b\"\ncommit = \"abc\"\ncontent_sha256 = \"z\"\n";
        let err = Lock::parse(bad_ak3).unwrap_err().to_string();
        assert!(err.contains("ak3: invalid commit"), "{err}");
        assert!(err.contains("ak3: invalid content_sha256"), "{err}");
        let bad_commit = "version = 4\n[[source]]\nid = \"a\"\nref = \"b\"\ncommit = \"abc\"\n";
        let err = Lock::parse(bad_commit).unwrap_err().to_string();
        assert!(err.contains("invalid commit"), "{err}");
    }

    #[test]
    fn older_versions_are_lock_invalid_before_anything_is_decoded() {
        // Each holds what version 4 cannot decode: a version 3 plugin
        // repository, a version 2 entry and plugin row from one, and a
        // version 1 vendor table and entries without from.
        let v3 = format!(
            "version = 3\n[[plugin_repo]]\nurl = \"https://e.org/p\"\nref = \"main\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n\
             [[plugin]]\nname = \"p\"\nfrom = \"repo:e.org/p\"\npath = \"p\"\ncommit = \"{SHA_A}\"\npermission = \"host\"\n"
        );
        let v2 = format!(
            "version = 2\n[[vendor]]\nid = \"lunar\"\nurl = \"https://e.org/v\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n[[plugin_repo]]\nurl = \"https://e.org/p\"\nref = \"main\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n"
        );
        let v1 = format!(
            "version = 1\n[vendor]\ncommit = \"{SHA_A}\"\nrepo = \"git@h:o/v.git\"\n[[external]]\nid = \"x\"\nurl = \"https://e.org/x\"\nref = \"main\"\ncommit = \"{SHA_B}\"\n"
        );
        for (text, version, hint) in [
            (&v3, 3, VERSION_3_HINT),
            (&v2, 2, VERSION_1_2_HINT),
            (&v1, 1, VERSION_1_2_HINT),
        ] {
            let err = Lock::parse(text).unwrap_err();
            assert_eq!(err.details.code, Some("lock.invalid"), "{version}: {err}");
            assert_eq!(
                err.to_string(),
                format!("lunar.lock is version {version}; this lunar reads version 4 only"),
                "{version}"
            );
            assert_eq!(err.details.hint.as_deref(), Some(hint), "{version}");
        }
        assert!(VERSION_3_HINT.starts_with(
            "lunar.lock is version 3; this lunar reads version 4 only. Move each `[plugins] repos` entry"
        ));
        assert!(VERSION_1_2_HINT.ends_with("then follow the version 3 steps"));
        // No version, or one that is not a number, is not decoded either.
        for text in [
            "[[plugin_repo]]\n",
            "version = \"4\"\n",
            "version = 5\nplugin_repo = 1\n",
        ] {
            let err = Lock::parse(text).unwrap_err();
            assert_eq!(err.details.code, Some("lock.invalid"), "{text}");
            assert!(
                err.to_string().contains("unsupported version"),
                "{text}: {err}"
            );
        }
        // A syntax error is still one, with its line.
        let err = Lock::parse("version = 3\n\n[lunar\n").unwrap_err();
        assert_eq!(
            err.details.at_ref().map(String::as_str),
            Some("lunar.lock:3")
        );
    }

    #[test]
    fn a_plugin_scope_round_trips_and_an_empty_one_is_not_written() {
        let base = format!(
            "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"https://e.org/v\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n\
             [[plugin]]\nname = \"p\"\nfrom = \"vendor:lunar\"\npath = \"p\"\ncommit = \"{SHA_A}\"\npermission = \"sandbox\"\n"
        );
        let lock = Lock::parse(&base).unwrap();
        assert!(lock.plugin("p").unwrap().scope.is_empty());
        let text = lock.to_toml().unwrap();
        assert!(!text.contains("scope"), "{text}");
        let scoped = Lock::parse(&format!(
            "{base}scope = [\"lunar-oplus\", \"lunar-xiaomi\"]\n"
        ))
        .unwrap();
        assert_eq!(
            scoped.plugin("p").unwrap().scope,
            ["lunar-oplus", "lunar-xiaomi"]
        );
        let text = scoped.to_toml().unwrap();
        assert!(
            text.contains(
                "    permission = \"sandbox\",\n    scope = [\n      \"lunar-oplus\",\n      \"lunar-xiaomi\",\n    ],\n"
            ),
            "{text}"
        );
        assert_eq!(Lock::parse(&text).unwrap(), scoped);
        for (scope, expected) in [
            (
                "[\"lunar-xiaomi\", \"lunar-oplus\"]",
                "scope must list vendor IDs sorted, each once",
            ),
            (
                "[\"lunar-oplus\", \"lunar-oplus\"]",
                "scope must list vendor IDs sorted, each once",
            ),
            ("[\"Bad ID\"]", "scope: vendor ID \"Bad ID\" is not valid"),
        ] {
            let err = Lock::parse(&format!("{base}scope = {scope}\n")).unwrap_err();
            assert_eq!(err.details.code, Some("lock.invalid"), "{scope}");
            assert!(err.to_string().contains(expected), "{scope}: {err}");
        }
    }

    #[test]
    fn whether_a_plugin_is_locked_does_not_depend_on_its_scope() {
        let locked = LockedPlugin {
            name: "p".to_string(),
            from: "vendor:lunar".to_string(),
            path: "tools/p".to_string(),
            commit: SHA_A.to_string(),
            permission: Permission::Sandbox,
            scope: Vec::new(),
            hooks: Vec::new(),
            gates: None,
            inspect: None,
        };
        let scoped = LockedPlugin {
            scope: vec!["lunar-xiaomi".to_string()],
            ..locked.clone()
        };
        assert!(locked.same_lock(&scoped) && scoped.same_lock(&locked));
        let changes: [fn(&mut LockedPlugin); 7] = [
            |p| p.name = "q".to_string(),
            |p| p.from = "vendor:other".to_string(),
            |p| p.path = "other/p".to_string(),
            |p| p.commit = SHA_B.to_string(),
            |p| p.permission = Permission::Host,
            |p| p.hooks = vec![lunar_plugin_api::Stage::Scan],
            |p| p.gates = Some(crate::plugin::gates::Gates::default()),
        ];
        for change in changes {
            let mut other = scoped.clone();
            change(&mut other);
            assert!(!locked.same_lock(&other), "{other:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_is_not_written_through_a_planted_link() {
        let dir = std::env::temp_dir().join(format!("lunar-lock-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.lock");
        fs::write(&other, "keep\n").unwrap();
        std::os::unix::fs::symlink(&other, dir.join("lunar.lock.new")).unwrap();
        let lock = Lock::default();
        assert!(lock.save_with(&dir, None).unwrap());
        assert_eq!(fs::read_to_string(&other).unwrap(), "keep\n");
        assert_eq!(Lock::load(&dir).unwrap(), lock);
        assert!(!dir.join("lunar.lock.new").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_from_is_rejected() {
        let bad = format!(
            "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"https://e.org/v\"\ncommit = \"{SHA_A}\"\nfrom = \"vendor:X\"\n"
        );
        let err = Lock::parse(&bad).unwrap_err().to_string();
        assert!(
            err.contains("vendor lunar: unknown from \"vendor:X\""),
            "{err}"
        );
        for (from, reason) in [
            ("someone", "expected \"project\""),
            ("addon:https://e.org/a", "must be written as"),
        ] {
            let bad = format!(
                "version = 4\n[[external]]\nid = \"x\"\nurl = \"https://e.org/x\"\nref = \"main\"\ncommit = \"{SHA_A}\"\nfrom = \"{from}\"\n"
            );
            let err = Lock::parse(&bad).unwrap_err().to_string();
            assert!(err.contains(reason), "{from}: {err}");
        }
    }

    #[test]
    fn every_entry_needs_from_and_accepts_every_declarer() {
        let entry = |from: &str| {
            format!(
                "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"https://e.org/v\"\ncommit = \"{SHA_A}\"\n{from}"
            )
        };
        let err = Lock::parse(&entry("")).unwrap_err().to_string();
        assert!(err.contains("vendor lunar: missing from"), "{err}");
        for from in ["project", "vendor:lunar", "addon:github.com/me/addon"] {
            let lock = Lock::parse(&entry(&format!("from = \"{from}\"\n"))).unwrap();
            assert_eq!(lock.vendor("lunar").unwrap().from, from);
        }
    }

    #[test]
    fn lock_urls_must_be_accepted_repository_urls() {
        let bad = format!(
            "version = 4\n[[vendor]]\nid = \"lunar\"\nurl = \"https://evil.example#@github.com/o/v\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n\
             [ak3]\nrepo = \"https://m.invalid?@github.com/osm0sis/AnyKernel3\"\nref = \"master\"\ncommit = \"{SHA_A}\"\ncontent_sha256 = \"{HASH}\"\n"
        );
        let err = Lock::parse(&bad).unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        let text = err.to_string();
        assert!(text.contains("vendor lunar: url"), "{text}");
        assert!(text.contains("ak3: url"), "{text}");
    }

    #[test]
    fn devices_are_validated() {
        let entry = |url: &str, commit: &str, from: &str| {
            format!(
                "[[devices]]\nurl = \"{url}\"\nref = \"main\"\ncommit = \"{commit}\"\nfrom = \"{from}\"\n"
            )
        };
        let good = format!(
            "version = 4\n{}{}",
            entry("https://e.org/b", SHA_B, "project"),
            entry("https://e.org/a", SHA_A, "project")
        );
        let lock = Lock::parse(&good).unwrap();
        // Sorted by URL, found by the normalized URL.
        assert_eq!(lock.devices[0].url, "https://e.org/a");
        assert_eq!(lock.devices_entry("git@e.org:b.git").unwrap().commit, SHA_B);
        assert_eq!(Lock::parse(&lock.to_toml().unwrap()).unwrap(), lock);
        assert!(Lock::parse("version = 4\ndevices = []\n").is_ok());
        let bad = format!(
            "version = 4\n{}{}{}",
            entry("https://e.org/a", "abc", "project"),
            entry("ssh://git@e.org/a.git", SHA_A, "someone"),
            entry("file:///tmp/data", SHA_A, "project")
        );
        let err = Lock::parse(&bad).unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        let text = err.to_string();
        for expected in [
            "devices https://e.org/a: invalid commit \"abc\"",
            "devices ssh://git@e.org/a.git: unknown from \"someone\"",
            "devices ssh://git@e.org/a.git is locked more than once",
            "devices file:///tmp/data: url",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        // A ref that could drive the terminal is refused.
        let err = Lock::parse(&good.replace("ref = \"main\"", "ref = \"main\\u001b[2J\""))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("devices https://e.org/a: ref \"main\\u{1b}[2J\" has a control character"),
            "{err}"
        );
    }

    #[test]
    fn vendor_plugins_are_locked_with_their_vendor() {
        let vendor = format!(
            "[[vendor]]\nid = \"lunar\"\nurl = \"https://e.org/v\"\ncommit = \"{SHA_A}\"\nfrom = \"project\"\n"
        );
        let entry = |name: &str, from: &str, path: &str, commit: &str| {
            format!(
                "[[plugin]]\nname = \"{name}\"\nfrom = \"{from}\"\npath = \"{path}\"\ncommit = \"{commit}\"\npermission = \"network\"\n"
            )
        };
        let good = format!(
            "version = 4\n{vendor}{}{}",
            entry("tune", "vendor:lunar", "tools/tune", SHA_A),
            entry("bench", "vendor:lunar", "bench", SHA_A)
        );
        let lock = Lock::parse(&good).unwrap();
        assert_eq!(lock.plugins[0].name, "bench");
        assert_eq!(lock.plugin("tune").unwrap().permission, Permission::Network);
        let text = lock.to_toml().unwrap();
        assert!(
            text.contains(&format!(
                "plugin = [\n  {{\n    name = \"bench\",\n    commit = \"{SHA_A}\",\n    from = \"vendor:lunar\",\n    path = \"bench\",\n    permission = \"network\",\n  }},\n"
            )),
            "{text}"
        );
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        let bad = format!(
            "version = 4\n{vendor}{}{}{}{}{}",
            entry("a", "vendor:other", "a", SHA_A),
            entry("b", "project", "b", SHA_A),
            entry("c", "vendor:lunar", "c", SHA_B),
            entry("d", "vendor:lunar", "../d", SHA_A),
            entry("e", "vendor:lunar", "tools/x", SHA_A)
        );
        let err = Lock::parse(&bad).unwrap_err();
        assert_eq!(err.details.code, Some("lock.invalid"));
        let text = err.to_string();
        for expected in [
            "plugin a: from \"vendor:other\" must be vendor:<id> of a vendor of this lock",
            "plugin b: from \"project\" must be vendor:<id>",
            &format!("plugin c: commit {SHA_B} is not the commit {SHA_A} of vendor lunar"),
            "plugin d: path \"../d\" must be a relative directory",
            "plugin e: path \"tools/x\" must be a relative directory of the repository named e",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let twice = format!(
            "version = 4\n{vendor}{}{}",
            entry("a", "vendor:lunar", "a", SHA_A),
            entry("a", "vendor:lunar", "x/a", SHA_A)
        );
        assert!(
            Lock::parse(&twice)
                .unwrap_err()
                .to_string()
                .contains("plugin a is locked more than once")
        );
        // A lock whose plugin is not at its vendor's commit is never written.
        let mut stale = Lock::parse(&good).unwrap();
        stale.set_vendor(LockedVendor {
            id: "lunar".to_string(),
            url: "https://e.org/v".to_string(),
            commit: SHA_B.to_string(),
            from: FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: None,
        });
        let dir = std::env::temp_dir().join(format!("lunar-lock-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let err = stale.save_with(&dir, None).unwrap_err();
        assert!(format!("{err:#}").contains("is not the commit"), "{err:#}");
        assert!(!Lock::path(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn identity(commit: Option<&str>, dirty: bool) -> Identity {
        Identity {
            version: "0.1.0".to_string(),
            commit: commit.map(str::to_string),
            dirty,
        }
    }

    #[test]
    fn the_lunar_table_pins_the_tool_and_round_trips() {
        let mut lock = sample();
        lock.set_tool(&identity(Some(SHA_A), false), crate::tool::OFFICIAL_URL)
            .unwrap();
        let text = lock.to_toml().unwrap();
        assert!(
            text.contains(&format!(
                "[lunar]\ncommit = \"{SHA_A}\"\nurl = \"{}\"\nversion = \"0.1.0\"\n",
                crate::tool::OFFICIAL_URL
            )),
            "{text}"
        );
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        assert_eq!(Lock::parse(&text).unwrap().to_toml().unwrap(), text);
        // A pin without a url is lunar's own repository.
        let bare = format!("version = 4\n[lunar]\nversion = \"0.1.0\"\ncommit = \"{SHA_A}\"\n");
        let tool = Lock::parse(&bare).unwrap().lunar.unwrap();
        assert_eq!(
            (tool.url.as_deref(), tool.url()),
            (None, crate::tool::OFFICIAL_URL)
        );
        let fork = format!(
            "version = 4\n[lunar]\nversion = \"0.1.0\"\ncommit = \"{SHA_A}\"\nurl = \"https://github.com/Fork/lunar\"\n"
        );
        assert_eq!(
            Lock::parse(&fork).unwrap().lunar.unwrap().url(),
            "https://github.com/Fork/lunar"
        );
        let hostile = format!(
            "version = 4\n[lunar]\nversion = \"0.1.0\"\ncommit = \"{SHA_A}\"\nurl = \"file:///tmp/lunar\"\n"
        );
        let err = Lock::parse(&hostile).unwrap_err().to_string();
        assert!(err.contains("lunar: url \"file:///tmp/lunar\""), "{err}");

        let bad = "version = 4\n[lunar]\nversion = \"\"\ncommit = \"abc\"\n";
        let err = Lock::parse(bad).unwrap_err().to_string();
        assert!(err.contains("lunar: invalid commit"), "{err}");
        assert!(err.contains("lunar: empty version"), "{err}");
    }

    #[test]
    fn only_the_pinned_clean_tool_matches() {
        let mut lock = Lock::default();
        assert!(lock.tool_mismatch(&identity(None, true)).is_none());
        lock.set_tool(&identity(Some(SHA_A), false), crate::tool::OFFICIAL_URL)
            .unwrap();
        assert!(lock.tool_mismatch(&identity(Some(SHA_A), false)).is_none());
        // Same commit, another version: a lunar built with edited version
        // metadata is not the pinned one either.
        let mut other_version = identity(Some(SHA_A), false);
        other_version.version = "0.2.0".to_string();
        for running in [
            identity(Some(SHA_B), false),
            identity(Some(SHA_A), true),
            identity(None, false),
            other_version,
        ] {
            let err = lock.tool_mismatch(&running).expect("a mismatch");
            assert_eq!(err.details.code, Some("lock.tool_mismatch"));
            assert_eq!(
                err.details.next,
                ["lunar tool install", "lunar lock --tool"]
            );
            let text = err.to_string();
            assert!(
                text.contains(&format!("the lock pins 0.1.0 at {SHA_A}")),
                "{text}"
            );
        }
        let text = lock
            .tool_mismatch(&identity(Some(SHA_A), true))
            .unwrap()
            .to_string();
        assert!(text.contains(&format!("at {SHA_A} (modified)")), "{text}");
    }

    #[test]
    fn a_modified_or_unknown_tool_cannot_be_pinned() {
        let mut lock = Lock::default();
        for running in [identity(Some(SHA_A), true), identity(None, false)] {
            let err = lock
                .set_tool(&running, crate::tool::OFFICIAL_URL)
                .unwrap_err();
            assert_eq!(err.details.code, Some("lock.tool_unpinnable"));
        }
        assert!(lock.lunar.is_none());
    }
}
