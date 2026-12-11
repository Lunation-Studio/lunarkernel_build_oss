// SPDX-License-Identifier: Apache-2.0
//! Build-chain plugins: discovery of plugin directories, their
//! `plugin.toml`, `lunar plugin run` (protocol v1: context in, result out)
//! and the build hooks that feature resolution runs (protocol v2,
//! [`hook`]). The
//! protocol types live in the `lunar-plugin-api` crate. A plugin runs with
//! the permission its `plugin.toml` declares: `sandbox` and `network` in
//! bubblewrap ([`sandbox`]), `host` directly on the host. Plugins come
//! from the project (`[plugins] paths`) and from its vendors ([`vendor`]);
//! a Rust plugin of a vendor is built by lunar ([`cargo`]).

pub mod cargo;
pub(crate) mod cargo_inputs;
/// Locked plugins that provide top-level commands, using protocol v2.
pub mod command;
pub mod discover;
pub mod embed;
pub mod gates;
pub mod hook;
pub mod inspect;
pub mod inspect_input;
pub mod inspect_record;
pub mod inspect_table;
pub mod keys;
pub mod kill;
pub mod provider;
pub mod requires;
pub mod run;
pub mod sandbox;
pub mod scaffold;
pub mod scan;
pub mod scan_facts;
pub mod scan_input;
pub mod scan_record;
pub mod schema;
mod source_tree;
pub mod tree;
mod v2;
pub mod vendor;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::trust::PluginLevel;

pub use discover::{discover, find, own_plugins, resolve_entry, search_dirs};
pub use lunar_plugin_api as api;
pub use run::{ResultState, RunOutcome, RunRecord, RunRequest};

pub const MANIFEST_FILE: &str = "plugin.toml";
pub const RUN_FILE: &str = "run.json";
pub const LOG_FILE: &str = "run.log";
/// Directory of a build's plugin runs: `dist/<build-id>/plugins/<name>/<run-id>`.
pub const RUNS_DIR: &str = "plugins";
/// Seconds an entry may run when neither `--timeout` nor `timeout` of
/// plugin.toml says otherwise.
pub const DEFAULT_TIMEOUT: u64 = 3600;
/// The longest timeout lunar takes, in seconds (seven days).
pub const MAX_TIMEOUT: u64 = 7 * 24 * 3600;

/// `plugin.toml` input, also serialized by `lunar plugin show --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(rename(serialize = "schema_version"))]
    pub schema: u32,
    pub name: String,
    pub version: String,
    #[serde(default, rename(serialize = "summary"))]
    pub description: String,
    /// What the entry may do; `sandbox` when the file does not say.
    #[serde(default)]
    pub permission: Permission,
    /// Seconds the entry may run before lunar kills it and every process
    /// it started; [`DEFAULT_TIMEOUT`] when the file does not say.
    /// `--timeout` of `lunar plugin run` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// What lunar starts; empty for a plugin that only registers profile
    /// keys, which runs nothing.
    #[serde(default, skip_serializing_if = "EntrySpec::is_empty")]
    pub entry: EntrySpec,
    /// The top-level profile table the plugin claims: every key in it is
    /// the plugin's ([`keys`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// The profile keys the plugin registers, by `<table>.<name>`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub keys: std::collections::BTreeMap<String, keys::KeySpec>,
    /// The build hooks the entry answers (protocol v2, [`hook`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<api::Stage>,
    /// The gates of the gated stages the entry answers ([`gates`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates: Option<gates::Gates>,
    /// What lunar looks for in objects and the image for the plugin that
    /// answers inspect ([`inspect_table`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspect: Option<inspect_table::InspectTable>,
    /// Names of data directories: `<name>/` at the root of each vendor of
    /// the plugin's scope holds files that its hooks read, not features.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<String>,
    /// Top-level lunar command names provided by the entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// Source trees the command may read inside the sandbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    /// The commands that `lunar mcp` offers as read-only tools, by
    /// command name ([`command::mcp`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mcp: std::collections::BTreeMap<String, command::mcp::McpTool>,
    /// The plugins and features the plugin needs ([`requires`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<requires::Entry>,
}

impl Manifest {
    /// What a lock row records and trust.toml caps: the permission of the
    /// entry, [`Permission::None`] for a plugin that only registers keys.
    pub fn effective_permission(&self) -> Permission {
        if self.runs() {
            self.permission
        } else {
            Permission::None
        }
    }

    /// Whether the plugin has an entry to run.
    pub fn runs(&self) -> bool {
        !self.entry.is_empty()
    }
}

/// `permission` of plugin.toml, ordered from the least to the most a
/// plugin may do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    /// Nothing runs: what a lock row records for a plugin without an
    /// entry, which only registers profile keys. plugin.toml cannot write
    /// it.
    None,
    /// In bubblewrap without network: system directories, the plugin
    /// directory and the build read-only, the run directory and the
    /// plugin's cache writable.
    #[default]
    Sandbox,
    /// The sandbox with the host's network.
    Network,
    /// Not isolated: the entry runs on the host as lunar does.
    Host,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::None => "none",
            Permission::Sandbox => "sandbox",
            Permission::Network => "network",
            Permission::Host => "host",
        }
    }

    /// The level of a trust.toml entry that allows this permission.
    pub fn level(self) -> PluginLevel {
        match self {
            Permission::None => PluginLevel::None,
            Permission::Sandbox => PluginLevel::Sandbox,
            Permission::Network => PluginLevel::Network,
            Permission::Host => PluginLevel::Host,
        }
    }

    /// `host (not isolated)` for host, the permission otherwise.
    pub fn shown(self) -> &'static str {
        match self {
            Permission::Host => "host (not isolated)",
            Permission::None => "none (registers keys only)",
            other => other.as_str(),
        }
    }
}

impl std::fmt::Display for Permission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who brings a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A directory of `[plugins] paths` in lunar.toml.
    Project,
    /// A directory that `plugins` of a vendor.toml of a vendor repository
    /// (the root vendor's or a member's) lists, read at the vendor commit
    /// of lunar.lock.
    Vendor {
        /// The vendor ID of lunar.toml.
        id: String,
        /// The vendor of the repository whose vendor.toml lists the
        /// plugin: the root vendor or one of its members, the one whose
        /// directory holds the plugin's.
        owner: String,
        /// The vendor's repository URL of lunar.toml.
        url: String,
        /// The plugin directory in the vendor repository.
        path: String,
        /// The locked vendor commit.
        commit: String,
    },
    /// A command plugin of a vendor that `lunar vendor add --global`
    /// installed for lunar's user ([`crate::global`]), read at the commit
    /// that global.toml records. It only provides commands: no hook, key
    /// or build of a project ever sees it.
    Global {
        /// The vendor ID of global.toml.
        id: String,
        /// The vendor's repository URL, normalized.
        url: String,
        /// The plugin directory in the vendor repository.
        path: String,
        /// The commit that global.toml records.
        commit: String,
        /// The cache of the global plugins (Cargo homes and built
        /// binaries), checked when the plugin was found: outside the
        /// project and lunar's user's alone.
        cache: PathBuf,
    },
}

impl Origin {
    /// `project`, `vendor:<id>` or `global:<id>`, as run.json, lunar.lock
    /// and global.toml record it.
    pub fn label(&self) -> String {
        match self {
            Origin::Project => "project".to_string(),
            Origin::Vendor { id, .. } => format!("vendor:{id}"),
            Origin::Global { id, .. } => format!("global:{id}"),
        }
    }

    /// The repository URL whose trust.toml entry caps the plugin: a
    /// vendor's URL as lunar.toml writes it; `None` for the project's own
    /// plugins and for a global plugin, which global.toml approves and
    /// no project's trust.toml caps.
    pub fn repository(&self) -> Option<&str> {
        match self {
            Origin::Project | Origin::Global { .. } => None,
            Origin::Vendor { url, .. } => Some(url),
        }
    }

    /// Whether the plugin is one of the global plugins.
    pub fn is_global(&self) -> bool {
        matches!(self, Origin::Global { .. })
    }
}

/// `[entry]`: a binary looked up next to lunar and in PATH, an executable
/// of the plugin directory with fixed arguments, or (for a vendor's
/// plugin) the Cargo package of the plugin directory that lunar builds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntrySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo: Option<String>,
}

impl EntrySpec {
    /// Whether none of bin, exec and cargo is set: no entry.
    pub fn is_empty(&self) -> bool {
        self.bin.is_none() && self.exec.is_none() && self.cargo.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct Plugin {
    pub name: String,
    /// Absolute path of the plugin directory.
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// The text of plugin.toml as it is on disk.
    pub manifest_text: String,
    pub origin: Origin,
    /// The directory in lunar's scratch directory that lunar created and
    /// extracted this plugin's locked commit into; `None` for a plugin
    /// read in place (the project's, a vendor working tree's). Only the
    /// code that extracts a plugin sets it: it is the evidence that lets a
    /// sandbox of the plugin bind its files from the scratch directory
    /// ([`Plugin::extracted_part`]).
    pub extracted: Option<PathBuf>,
}

impl Plugin {
    /// `bin:<name>`, `exec:<path>` or `cargo:<package>`.
    pub fn entry_label(&self) -> String {
        let entry = &self.manifest.entry;
        match (&entry.bin, &entry.exec, &entry.cargo) {
            (Some(bin), _, _) => format!("bin:{bin}"),
            (None, Some(exec), _) => format!("exec:{}", exec[0]),
            (None, None, Some(package)) => format!("cargo:{package}"),
            (None, None, None) => "-".to_string(),
        }
    }

    /// `dir` (the plugin directory or the Cargo root it lies in) when it
    /// is or lies below the directory that lunar extracted this plugin to
    /// ([`Plugin::extracted`]), with no `..` on the way: what a sandbox of
    /// the plugin may bind from the scratch directory. `None` for a plugin
    /// read in place, wherever it lies.
    pub fn extracted_part<'a>(&self, dir: &'a Path) -> Option<&'a Path> {
        let below = dir.strip_prefix(self.extracted.as_deref()?).ok()?;
        below
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
            .then_some(dir)
    }
}

/// The program to start and its fixed arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEntry {
    pub program: PathBuf,
    pub args: Vec<String>,
}
