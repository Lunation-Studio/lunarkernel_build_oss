// SPDX-License-Identifier: Apache-2.0
//! Protocol types of lunar build-chain plugins.
//!
//! Version 1, `lunar plugin run`: lunar writes a [`Context`] to the entry's
//! stdin and to `context.json` in the run directory; the entry writes a
//! [`PluginResult`] to `result.json` there. Exit codes: 0 passed or skipped,
//! 3 failed, 4 the plugin cannot use its arguments or the context, anything
//! else an error.
//!
//! Version 2, build hooks (`hooks` of plugin.toml): during feature
//! resolution (and, for `embed`, between staging and the kernel build)
//! lunar writes a [`HookContext`] the same way, and the entry writes a
//! [`HookResult`]; exit 0 means the result is there to read, anything else
//! that the hook failed.
//!
//! Version 2, command plugins (`commands` of plugin.toml): for `lunar
//! <command>` lunar writes a [`CommandContext`] with the laid-out sources
//! and a [`VendorIndex`], and the entry writes a [`CommandResult`]; exit 0
//! means the result is there to read.
//!
//! Version 2, `scan` hooks: see [`scan`]; `generate` hooks: see
//! [`generate`].
//!
//! Fields are only ever added; a change to an existing field raises
//! [`SCHEMA_VERSION`] (or [`HOOK_SCHEMA_VERSION`]). Readers of a context
//! ignore fields they do not know; lunar rejects a hook result with a field
//! it does not know, since it could not honour it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod facts;
pub mod generate;
pub mod inspect;
pub mod scan;

/// The glue of an object, which the requests of [`generate`] and the
/// contexts of [`inspect`] carry.
pub use generate::ObjectGlue;
/// The Rust runtime as the provider declares it, which the contexts of
/// [`scan`], [`generate`] and [`inspect`] carry.
pub use scan::ScanRuntime;
/// A fact with its completion and a gate's failure, which the results of
/// [`scan`] and [`inspect`] carry.
pub use scan::{
    Fact,
    Failure,
    FailureKind, //
};

pub const SCHEMA_VERSION: u32 = 1;

/// The name of the context file in the run directory.
pub const CONTEXT_FILE: &str = "context.json";
/// The name of the result file the entry writes into the run directory.
pub const RESULT_FILE: &str = "result.json";

/// Exit codes of a plugin entry.
pub const EXIT_PASSED: i32 = 0;
pub const EXIT_FAILED: i32 = 3;
pub const EXIT_REJECTED: i32 = 4;

/// Serial console lines that mean the kernel panicked or oopsed.
pub const PANIC_PATTERNS: &[&str] = &[
    "Kernel panic",
    "Internal error: Oops",
    "Unable to handle kernel",
    "kernel BUG at",
];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Context {
    pub schema_version: u32,
    pub plugin: PluginInfo,
    pub run: RunInfo,
    pub lunar: LunarInfo,
    pub build: BuildInfo,
    /// The resolved runner kind: `host` or `container`.
    pub runner: String,
    /// `general.jobs` resolved to a number (or the caller's --jobs).
    pub jobs: u32,
    /// The plugin's `requires`, each judged for this run; absent when
    /// plugin.toml has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
}

/// One entry of `requires` of plugin.toml as lunar judged it for a run:
/// what it names, whether it is met and why not. A plugin turns off what
/// an optional entry `enables` when `met` is `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    /// The plugin the entry names; `None` for a feature entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// The feature ID the entry names; `None` for a plugin entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    #[serde(default)]
    pub optional: bool,
    /// What the plugin does only when the entry is met (optional entries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enables: Option<String>,
    /// `true` when met, `false` when not, `null` when only the build
    /// decides (a feature entry outside a build).
    #[serde(default)]
    pub met: Option<bool>,
    /// Why the entry is not met, or what decides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// For a met plugin entry: where the plugin that meets it comes from
    /// (`project` or `vendor:<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunInfo {
    pub id: String,
    pub dir: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LunarInfo {
    pub exe: PathBuf,
    /// The command line a plugin must start with when it calls lunar back:
    /// the same --home, --project and (when given) --runner as this run.
    pub argv_prefix: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildInfo {
    pub id: String,
    pub dist: PathBuf,
    pub profile: Option<String>,
    pub source: String,
    pub kernel_release: String,
    pub version: String,
    pub features: Vec<String>,
    pub image: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub build_json: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Fail,
    Skip,
}

/// One check; the same shape as the checks of lunar's QEMU boot report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    #[serde(default)]
    pub expected: Option<String>,
    #[serde(default)]
    pub actual: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

impl Check {
    pub fn new(name: impl Into<String>, passed: bool) -> Self {
        Self {
            name: name.into(),
            status: if passed {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            expected: None,
            actual: None,
            note: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Better {
    Higher,
    Lower,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    pub name: String,
    pub value: f64,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub better: Option<Better>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultStatus {
    Passed,
    Failed,
    Skipped,
}

impl ResultStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultStatus::Passed => "passed",
            ResultStatus::Failed => "failed",
            ResultStatus::Skipped => "skipped",
        }
    }
}

/// `result.json`, written by the plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginResult {
    pub schema_version: u32,
    pub plugin: String,
    #[serde(default)]
    pub plugin_version: String,
    pub build_id: String,
    pub status: ResultStatus,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub checks: Vec<Check>,
    #[serde(default)]
    pub metrics: Vec<Metric>,
    /// Paths relative to the run directory.
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// The `schema_version` of a build hook's context and result.
pub const HOOK_SCHEMA_VERSION: u32 = 2;

/// A build hook: when during feature resolution lunar runs it.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Before the features are planned: the hook may select features.
    #[default]
    Plan,
    /// After planning: the hook may set options of planned features and
    /// say what the build expects.
    Configure,
    /// After staging, before a kernel build pass: a vendor's plugin writes
    /// the `generated` files of selected builtin features of its vendor
    /// and names the blobs lunar writes for them.
    Embed,
    /// The Rust runtime provider's plugin reports facts and findings about
    /// copies of feature sources ([`scan`]).
    Scan,
    /// The Rust runtime provider's plugin renders the files that staging
    /// generates from requests lunar judged ([`generate`]).
    Generate,
    /// The Rust runtime provider's plugin reports facts and findings about
    /// copies of the objects a build compiled ([`inspect`]).
    Inspect,
}

impl Stage {
    /// The stages of the build hook engine; [`Stage::Scan`],
    /// [`Stage::Generate`] and [`Stage::Inspect`] have their own runners.
    pub const ALL: [Stage; 3] = [Stage::Plan, Stage::Configure, Stage::Embed];

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Plan => "plan",
            Stage::Configure => "configure",
            Stage::Embed => "embed",
            Stage::Scan => "scan",
            Stage::Generate => "generate",
            Stage::Inspect => "inspect",
        }
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `context.json` of a build hook.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookContext {
    pub schema_version: u32,
    pub stage: Stage,
    /// At `embed`: 1 for the placeholders before the first kernel build
    /// pass, 2 for the files of the second pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    pub plugin: HookPlugin,
    pub run: HookRun,
    pub build: HookBuild,
    /// The features whose manifest names this plugin (`plugin`), in its
    /// scope, sorted: the features its hooks select, configure and write.
    /// At `plan` they are often not planned yet.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Every key the plugin registers, by `<table>.<name>`: the merged
    /// value (the default when no file writes it) and the files that write
    /// it (`file:line`, empty for a default).
    #[serde(default)]
    pub keys: BTreeMap<String, HookKey>,
    /// The features in the plugin's scope: at `plan` those the profile,
    /// the board layers and the keys name; at `configure` the planned ones,
    /// each with its declared options; at `embed` the planned targets
    /// assigned to this plugin, each with its `generated` entries.
    #[serde(default)]
    pub features: Vec<HookFeature>,
    /// The `*.toml` files of the plugin's data directories in the vendors
    /// of its scope, parsed.
    #[serde(default)]
    pub data: Vec<HookData>,
    /// At `plan`: the selected module groups that lunar builds. At
    /// `embed`, only for the plugin of the vendor whose feature takes the
    /// blobs: those groups again, in round 2 with their members and
    /// providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<HookGroup>>,
    /// At `embed` round 2, only for the plugin of the vendor whose feature
    /// takes the blobs: every module lunar built and signed for the
    /// groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<Vec<HookModule>>,
    /// At `embed` round 2, with `modules`: the name of the file of facts
    /// in the run directory (`facts.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<String>,
    /// The plugin's `requires` (plugin entries only), each judged; absent
    /// when plugin.toml has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookPlugin {
    pub name: String,
    pub version: String,
    /// The plugin directory inside the sandbox.
    pub dir: PathBuf,
    /// The vendor that brings the plugin; `None` for the project's own.
    pub vendor: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookRun {
    /// The run directory, the only writable directory; removed afterwards.
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookBuild {
    pub profile: Option<String>,
    /// The kernel branch of the build.
    pub branch: String,
    pub device: Option<String>,
    /// The device's stock module sets, in the device's order.
    #[serde(default)]
    pub sets: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookKey {
    pub value: serde_json::Value,
    #[serde(default)]
    pub origins: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookFeature {
    pub id: String,
    pub vendor: String,
    /// `builtin` or `module`.
    pub mode: String,
    #[serde(default)]
    pub replaces_modules: Vec<String>,
    /// At `configure`: the options the feature declares, by name, each
    /// with its type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, HookOption>>,
    /// At `embed`: the feature's `generated` entries as build.toml lists
    /// them, the blob directory with its trailing `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<Vec<String>>,
    /// At `embed`: the feature's blob directory (`blobs/`), if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blobs: Option<String>,
}

/// A module group that lunar builds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookGroup {
    /// The group's directory ID in its vendor or source repository.
    pub id: String,
    /// The `id` of its group.toml (embed only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The vendor or source repository that brings it.
    pub vendor: String,
    /// Its member modules (embed round 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<String>>,
    /// The stock modules that provide its symbols, in the first set
    /// (embed round 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<String>>,
}

/// A module lunar built and signed for a module group; lunar writes it,
/// compressed, as `<blob dir>/<name>.ko.zst` when a result asks for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookModule {
    pub name: String,
    /// The [`HookGroup::id`] of its group.
    pub group: String,
    /// The sha256 of the module as the group build made it.
    pub raw_sha256: String,
    /// The sha256 and size of the signed module.
    pub sha256: String,
    pub size: u64,
    /// The sha256 and size of the compressed blob.
    pub zst_sha256: String,
    pub zst_size: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookOption {
    /// `bool`, `tristate`, `string`, `int`, `hex` or `enum`.
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HookData {
    /// The vendor whose root holds the file.
    pub vendor: String,
    /// The data directory's name.
    pub dir: String,
    /// The file's path from the vendor's root, such as
    /// `blocklists/qcom-debug.toml`.
    pub file: String,
    pub value: serde_json::Value,
}

/// `result.json` of a build hook. `plan` may answer only `select`,
/// `warnings` and `errors`; `configure` only `options`, `expect`, `record`,
/// `warnings` and `errors`; `embed` only `embed`, `record` (round 2),
/// `warnings` and `errors`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookResult {
    pub schema_version: u32,
    /// Feature IDs the build selects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<Vec<String>>,
    /// Values of declared options of planned features: feature ID to
    /// option name to value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<HookExpect>,
    /// At `embed`: per feature, the files the plugin wrote below
    /// `files/<feature>/` of the run directory and the modules whose blobs
    /// lunar writes into the feature's blob directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<Vec<HookEmbed>>,
    /// What build.json records for the plugin and the stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<serde_json::Value>,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Problems that stop the build.
    #[serde(default)]
    pub errors: Vec<String>,
}

/// What the build expects of the kernel it makes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookExpect {
    /// Modules the kernel must not load, each with why.
    #[serde(default)]
    pub modules_not_loaded: Vec<NotLoaded>,
    /// The kernel log line that says a module was not loaded, with one
    /// `{name}` where the module's name goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_loaded_log: Option<String>,
}

/// One feature of an `embed` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEmbed {
    /// The feature ID.
    pub feature: String,
    /// Paths of the feature's `generated` entries, each written at
    /// `files/<feature>/<path>` in the run directory.
    #[serde(default)]
    pub files: Vec<String>,
    /// Names of modules of the context's `modules`.
    #[serde(default)]
    pub blobs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotLoaded {
    pub name: String,
    pub origin: String,
}

/// The `stage` of a command plugin's context: a command plugin answers one
/// stage only.
pub const COMMAND_STAGE: &str = "command";

/// The `schema_version` of the vendor index in a command's context.
pub const VENDOR_INDEX_SCHEMA_VERSION: u32 = 1;

/// `context.json` of a command plugin (`commands` of plugin.toml): lunar
/// runs the entry once for `lunar <command> ...`. `schema_version` is
/// [`HOOK_SCHEMA_VERSION`] and `stage` is [`COMMAND_STAGE`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandContext {
    pub schema_version: u32,
    pub stage: String,
    pub plugin: CommandPlugin,
    pub run: HookRun,
    pub command: Command,
    /// The output tree, when `--out` was given.
    #[serde(default)]
    pub out: Option<CommandOut>,
    /// The sources the plugin reads (`reads` of plugin.toml), laid out
    /// read-only.
    #[serde(default)]
    pub sources: CommandSources,
    /// lunar's view of the `vendor` source, when the plugin reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_index: Option<VendorIndex>,
    /// The plugin's `requires`, each judged without a build; absent when
    /// plugin.toml has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandPlugin {
    pub name: String,
    pub version: String,
    /// The plugin directory inside the sandbox.
    pub dir: PathBuf,
    /// Where the plugin comes from: `vendor:<id>`.
    pub from: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Command {
    /// The command word.
    pub name: String,
    /// The arguments after the command word, without the options lunar
    /// takes itself (`--json`, `--out`, `--input` and the source options).
    #[serde(default)]
    pub args: Vec<String>,
    /// Whether lunar prints the result's `document` (`--json`).
    #[serde(default)]
    pub json: bool,
    /// The JSON object of `--input`, at most 64 KiB as written; absent
    /// without it. lunar checks only that it is an object: the plugin
    /// checks it against the input schema of its `[mcp.<command>]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandOut {
    /// Where the plugin writes the tree, inside the sandbox.
    pub dir: PathBuf,
    /// `--out` as the user gave it, for the report.
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandSources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<CommandSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lunar: Option<CommandSource>,
    /// The `plugins` source: at most one vendor without features.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<Vec<CommandSource>>,
}

/// A source laid out for a command: a locked commit or a working tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandSource {
    /// The laid-out tree inside the sandbox; `None` when the source is
    /// unavailable.
    pub dir: Option<PathBuf>,
    /// The vendor of the `vendor` source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The repository of a `plugins` source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The locked commit; `None` for a working tree.
    pub commit: Option<String>,
    /// The working tree as lunar shows it; `None` for a commit.
    pub path: Option<String>,
    pub dirty: bool,
    /// Why the source is not laid out, and what to do about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// lunar's view of a vendor tree: what a command needs to know about its
/// features without reading the vendor format itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VendorIndex {
    pub schema_version: u32,
    /// The vendor of the tree.
    pub vendor: String,
    /// The root vendor, then its members in declared order.
    #[serde(default)]
    pub vendors: Vec<IndexedVendor>,
    #[serde(default)]
    pub features: Vec<IndexedFeature>,
    #[serde(default)]
    pub groups: Vec<IndexedGroup>,
    /// Directories that hold a `subsystem.toml`.
    #[serde(default)]
    pub subsystems: Vec<String>,
    /// Every allow check by name: `feature` when its scope is a feature
    /// ID, otherwise `path`.
    #[serde(default)]
    pub allow_scopes: BTreeMap<String, String>,
    /// The module groups that lunar.lock locks from other vendors.
    #[serde(default)]
    pub other_groups: Vec<String>,
    /// What keeps lunar from reading the tree reliably: index errors,
    /// manifests that do not parse, features without a license.
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexedVendor {
    pub id: String,
    /// The vendor's directory; empty for the root vendor.
    pub dir: String,
    /// `public` or `private`; `None` without a `vendor.toml`.
    pub visibility: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexedFeature {
    pub id: String,
    /// The effective visibility: the feature's own, otherwise its vendor's.
    pub visibility: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Every feature it requires, written or derived from its sources.
    #[serde(default)]
    pub requires: Vec<String>,
    /// The requirements its manifest.toml writes.
    #[serde(default)]
    pub requires_written: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexedGroup {
    pub id: String,
    /// The visibility of the group's vendor.
    pub visibility: Option<String>,
}

/// `result.json` of a command plugin. lunar exits with `exit`: 0 and 3 come
/// with `document` and `text`, 1 with `error`, 4 with either.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandResult {
    pub schema_version: u32,
    pub exit: u8,
    /// What `--json` prints.
    #[serde(default)]
    pub document: Option<serde_json::Value>,
    /// What lunar prints without `--json`.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub error: Option<CommandError>,
}

/// An error that lunar prints as one of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandError {
    /// `<area>.<name>`, such as `publish.config_invalid`.
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default)]
    pub next: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            schema_version: SCHEMA_VERSION,
            plugin: PluginInfo {
                name: "zram-stress".to_string(),
                version: "1".to_string(),
                dir: PathBuf::from("/abs/plugins/zram-stress"),
            },
            run: RunInfo {
                id: "20261114T110000".to_string(),
                dir: PathBuf::from("/abs/run"),
                args: vec!["--mode".to_string(), "writeback".to_string()],
            },
            lunar: LunarInfo {
                exe: PathBuf::from("/abs/lunar"),
                argv_prefix: vec!["/abs/lunar".to_string(), "--home".to_string()],
            },
            build: BuildInfo {
                id: "b1".to_string(),
                dist: PathBuf::from("/abs/dist/b1"),
                profile: Some("gki-android14-6.1".to_string()),
                source: "android14-6.1".to_string(),
                kernel_release: "6.1.1".to_string(),
                version: "nightly.2026-11-14".to_string(),
                features: vec!["core/info".to_string()],
                image: Some(PathBuf::from("/abs/dist/b1/Image")),
                config: None,
                build_json: PathBuf::from("/abs/dist/b1/build.json"),
            },
            runner: "host".to_string(),
            jobs: 4,
            requires: vec![Requirement {
                feature: Some("oems/acme/mm/zram".to_string()),
                optional: true,
                enables: Some("Checks of the acme zram group".to_string()),
                met: Some(false),
                why: Some("vendor acme is not loaded".to_string()),
                ..Requirement::default()
            }],
        }
    }

    #[test]
    fn the_context_survives_a_round_trip() {
        let context = context();
        let text = serde_json::to_string_pretty(&context).unwrap();
        assert_eq!(serde_json::from_str::<Context>(&text).unwrap(), context);
    }

    #[test]
    fn the_context_tolerates_missing_and_unknown_fields() {
        let context: Context =
            serde_json::from_str(r#"{"schema_version": 1, "later": true, "build": {"id": "b"}}"#)
                .unwrap();
        assert_eq!(context.build.id, "b");
        assert!(context.run.args.is_empty());
    }

    #[test]
    fn a_hook_result_rejects_fields_it_does_not_know() {
        let ok: HookResult = serde_json::from_str(
            r#"{"schema_version": 2, "select": ["core/x"], "warnings": ["w"]}"#,
        )
        .unwrap();
        assert_eq!(ok.select.as_deref(), Some(&["core/x".to_string()][..]));
        assert!(ok.options.is_none() && ok.errors.is_empty());
        assert!(
            serde_json::from_str::<HookResult>(r#"{"schema_version": 2, "selects": []}"#).is_err()
        );
        let stage: Stage = serde_json::from_str(r#""configure""#).unwrap();
        assert_eq!(stage, Stage::Configure);
        let embed: HookResult = serde_json::from_str(
            r#"{"schema_version": 2, "embed": [{"feature": "core/x", "files": ["t.h"], "blobs": ["m"]}]}"#,
        )
        .unwrap();
        assert_eq!(embed.embed.unwrap()[0].blobs, ["m"]);
        assert!(
            serde_json::from_str::<HookResult>(
                r#"{"schema_version": 2, "embed": [{"feature": "core/x", "file": []}]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn an_embed_context_names_its_round_and_leaves_out_what_other_stages_lack() {
        let plan = HookContext {
            schema_version: HOOK_SCHEMA_VERSION,
            ..HookContext::default()
        };
        let text = serde_json::to_string(&plan).unwrap();
        for absent in ["round", "groups", "modules", "facts", "generated"] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
        assert!(text.contains(r#""sets":[]"#), "{text}");
        let embed = HookContext {
            schema_version: HOOK_SCHEMA_VERSION,
            stage: Stage::Embed,
            round: Some(2),
            facts: Some("facts.json".to_string()),
            ..HookContext::default()
        };
        let text = serde_json::to_string(&embed).unwrap();
        assert!(text.contains(r#""stage":"embed","round":2"#), "{text}");
        assert_eq!(serde_json::from_str::<HookContext>(&text).unwrap(), embed);
    }

    #[test]
    fn a_command_result_rejects_fields_it_does_not_know() {
        let ok: CommandResult = serde_json::from_str(
            r#"{"schema_version": 2, "exit": 4, "error": {"code": "publish.target_unknown", "message": "m", "next": ["x"]}}"#,
        )
        .unwrap();
        assert_eq!(ok.exit, 4);
        assert_eq!(ok.error.unwrap().next, ["x"]);
        assert!(
            serde_json::from_str::<CommandResult>(
                r#"{"schema_version": 2, "exit": 0, "verify": []}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CommandResult>(
                r#"{"schema_version": 2, "exit": 1, "error": {"code": "a.b", "message": "m", "extra": 1}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn the_command_context_tolerates_unknown_fields_and_survives_a_round_trip() {
        let context: CommandContext = serde_json::from_str(
            r#"{"schema_version": 2, "stage": "command", "later": true,
                "plugin": {"name": "publish", "version": "1", "dir": "/lunar/plugin", "from": "vendor:x"},
                "run": {"dir": "/lunar/run"},
                "command": {"name": "publish", "args": ["vendor"], "json": true},
                "out": null,
                "sources": {"vendor": {"dir": "/lunar/src/vendor", "id": "lunar", "commit": "c", "path": null, "dirty": false}},
                "vendor_index": {"schema_version": 1, "vendor": "lunar", "features": [{"id": "core/x", "visibility": null}]}}"#,
        )
        .unwrap();
        assert_eq!(context.stage, COMMAND_STAGE);
        assert!(context.command.json && context.out.is_none());
        let index = context.vendor_index.as_ref().unwrap();
        assert_eq!(index.features[0].visibility, None);
        assert!(context.sources.lunar.is_none());
        let again: CommandContext =
            serde_json::from_str(&serde_json::to_string(&context).unwrap()).unwrap();
        assert_eq!(again, context);
    }

    #[test]
    fn the_result_survives_a_round_trip() {
        let mut check = Check::new("zram.swapon", true);
        check.expected = Some("rc=0".to_string());
        let result = PluginResult {
            schema_version: SCHEMA_VERSION,
            plugin: "zram-stress".to_string(),
            plugin_version: "1".to_string(),
            build_id: "b1".to_string(),
            status: ResultStatus::Passed,
            summary: "ok".to_string(),
            checks: vec![check],
            metrics: vec![Metric {
                name: "swap_used".to_string(),
                value: 96000.0,
                unit: "kB".to_string(),
                better: Some(Better::Higher),
            }],
            artifacts: vec!["qemu.json".to_string()],
            notes: vec![],
        };
        let text = serde_json::to_string(&result).unwrap();
        assert!(text.contains(r#""status":"passed""#) && text.contains(r#""better":"higher""#));
        assert_eq!(serde_json::from_str::<PluginResult>(&text).unwrap(), result);
    }
}
