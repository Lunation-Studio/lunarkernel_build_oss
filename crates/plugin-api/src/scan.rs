// SPDX-License-Identifier: Apache-2.0
//! The `scan` stage of build hooks: the provider's plugin (`rust_runtime`
//! of the provider's `[provides]`) reads copies of feature sources and
//! reports facts and findings about them; lunar keeps every judgment.
//!
//! lunar copies the sources of each unit into [`SCAN_INPUT_DIR`] (read-only
//! in the sandbox), writes a [`ScanContext`] to `context.json` in the run
//! directory and to stdin, and reads the [`ScanResult`] the entry writes to
//! `result.json` there. Exit 0 means the result is there to read; 4 means
//! the plugin cannot read the context (such as another
//! [`SCAN_SCHEMA_VERSION`]); anything else that the hook failed.
//!
//! Readers of a context ignore fields they do not know; lunar rejects a
//! result with a field it does not know. The vendor plugin keeps a verbatim
//! copy of this file and of [`crate::facts`], whose types this module
//! re-exports, so both depend on serde and the standard library alone.

use serde::{
    Deserialize,
    Serialize, //
};

pub use crate::facts::*;
use crate::{
    HookPlugin,
    HookRun,
    Stage, //
};

/// The `schema_version` of a scan context and result; raised only when the
/// meaning of an existing field changes.
pub const SCAN_SCHEMA_VERSION: u32 = 2;
/// Where the copied sources are inside the sandbox.
pub const SCAN_INPUT_DIR: &str = "/lunar/in";
/// The default time limit of a scan, in seconds; `timeout` of plugin.toml
/// overrides it.
pub const SCAN_TIMEOUT: u64 = 600;
/// The most bytes of a `result.json`.
pub const SCAN_RESULT_LIMIT: u64 = 16 << 20;
/// The most bytes of one finding message or one link of a failure chain.
pub const SCAN_TEXT_LIMIT: usize = 64 << 10;

/// The kinds of facts every unit's result carries, by their field names in
/// [`ScanFacts`].
pub const FACT_KINDS: [&str; 24] = [
    "unsafe_sites",
    "macro_style",
    "raw_sites",
    "kernel_paths",
    "public_kernel_paths",
    "unstable_paths",
    "core_ffi_paths",
    "native_exports",
    "header_refs",
    "c_data_sites",
    "imports",
    "provider_index",
    "bindgen_uses",
    "kernel_type_roots",
    "modules",
    "params",
    "crates",
    "glue",
    "hook_sites",
    "abi",
    "path_attrs",
    "trace_decls",
    "facade_uses",
    "facade_table",
];

/// `context.json` of a scan.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanContext {
    /// [`SCAN_SCHEMA_VERSION`]; a plugin that reads another one exits 4.
    pub schema_version: u32,
    /// Always [`Stage::Scan`].
    pub stage: Stage,
    pub plugin: HookPlugin,
    pub run: HookRun,
    /// Which tree the sources were copied from.
    pub view: ScanView,
    pub runtime: ScanRuntime,
    /// The scan gates the plugin answers, in the order of its lock row (of
    /// its plugin.toml for a working tree).
    pub gates: Vec<String>,
    /// The units, by `id`. Exemption entries are never part of a context.
    pub units: Vec<ScanUnit>,
}

/// The tree a scan reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanView {
    /// The vendor tree a command reads: every feature of it in the
    /// runtime's scope, for the checks and for deriving definitions.
    #[default]
    Full,
    /// The staged vendor view of a plan or a build: the bytes it compiles,
    /// of the selected features.
    Staged,
}

/// The Rust runtime as the provider declares it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRuntime {
    /// The ID of the feature that provides the runtime.
    pub feature: String,
    /// Its crates, the first one the crate of its C types.
    pub crates: Vec<String>,
}

/// One feature to scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanUnit {
    pub id: String,
    pub vendor: String,
    /// The copy of the feature directory, relative to [`SCAN_INPUT_DIR`]:
    /// `src/<id>`. A nested feature points into the copy of its parent.
    pub dir: String,
    /// The feature directory as lunar resolved it; only for the paths of
    /// messages that name a source.
    pub real: String,
    /// Every regular file of the feature, relative to `dir`, in path order,
    /// including those lunar did not copy (only `.rs`, `.c` and `.h` files
    /// are copied).
    pub files: Vec<String>,
    /// The `.rs`, `.c` and `.h` files of `files` that lunar could not read
    /// and so did not copy.
    #[serde(default)]
    pub unread: Vec<String>,
    /// The feature's Rust FFI boundaries; `None` when lunar cannot work
    /// them out.
    #[serde(default)]
    pub boundaries: Option<ScanBoundaries>,
    /// The Rust roots of the feature's objects: every `.rs` source of each
    /// object and its parts, in object order, each once (where it first
    /// occurs).
    #[serde(default)]
    pub rust_roots: Vec<ScanRoot>,
    /// The struct tags that `[rust.bindgen]` generates: the kernel types of
    /// its golden and the types of the feature's own headers, sorted.
    #[serde(default)]
    pub bindgen_types: Vec<String>,
    /// The kernel types that the feature's golden `abi/kernel-types.txt`
    /// lists, with or without `[rust.bindgen]`, sorted: the signatures that
    /// it provides to importing features may name them.
    #[serde(default)]
    pub kernel_types: Vec<String>,
}

/// One Rust root of a feature.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRoot {
    /// Relative to the feature directory.
    pub path: String,
    /// Whether it is the Rust leaf of an object with `glue = true`.
    #[serde(default)]
    pub glue: bool,
}

/// The Rust FFI boundaries of a feature.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanBoundaries {
    /// Its `ffi/` directories that hold a `mod.rs`, relative to the feature
    /// directory.
    pub dirs: Vec<String>,
    /// With `rust.bindgen`, the boundary whose files may include the
    /// generated `ffi_bindings.rs`.
    #[serde(default)]
    pub bindgen: Option<String>,
}

/// `result.json` of a scan: one entry per unit of the context, each with
/// one entry per gate and every kind of fact.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanResult {
    pub schema_version: u32,
    pub units: Vec<UnitResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitResult {
    /// The [`ScanUnit::id`].
    pub id: String,
    pub gates: Vec<GateResult>,
    pub facts: ScanFacts,
}

/// What one gate found in one unit: findings, or a failure.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateResult {
    pub gate: String,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// A problem with one of the gate's codes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub code: String,
    /// A file of the unit's `files`; `None` for the unit itself.
    #[serde(default)]
    pub file: Option<String>,
    /// From 1.
    #[serde(default)]
    pub line: Option<u32>,
    pub message: String,
}

/// Why a gate could not answer for a unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub kind: FailureKind,
    /// The error and its causes, outermost first; never empty.
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FailureKind {
    /// An input could not be read.
    Unreadable,
    /// The input is not what the gate can judge.
    #[default]
    Malformed,
    /// The plugin failed.
    Internal,
}

/// The facts of one unit. Every kind must be there; a missing one makes
/// lunar treat what depends on it as malformed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsafe_sites: Option<Fact<UnsafeSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macro_style: Option<Fact<MacroStyle>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sites: Option<Fact<PathSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_paths: Option<Fact<PathSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_kernel_paths: Option<Fact<PathSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unstable_paths: Option<Fact<PathSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_ffi_paths: Option<Fact<PathSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_exports: Option<Fact<NativeExports>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_refs: Option<Fact<HeaderRefs>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c_data_sites: Option<Fact<CDataSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<Fact<Imports>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_index: Option<Fact<ProviderIndex>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bindgen_uses: Option<Fact<OutputUses>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_type_roots: Option<Fact<KernelTypeRoots>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<Fact<RustModules>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Fact<RustParams>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crates: Option<Fact<RustCrates>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glue: Option<Fact<GlueScans>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_sites: Option<Fact<HookSites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi: Option<Fact<AbiFacts>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_attrs: Option<Fact<PathAttrs>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_decls: Option<Fact<TraceDecls>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facade_uses: Option<Fact<FacadeUses>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facade_table: Option<Fact<FacadeTable>>,
}

impl ScanFacts {
    /// The kinds of [`FACT_KINDS`] that are missing.
    pub fn missing(&self) -> Vec<&'static str> {
        let present = [
            self.unsafe_sites.is_some(),
            self.macro_style.is_some(),
            self.raw_sites.is_some(),
            self.kernel_paths.is_some(),
            self.public_kernel_paths.is_some(),
            self.unstable_paths.is_some(),
            self.core_ffi_paths.is_some(),
            self.native_exports.is_some(),
            self.header_refs.is_some(),
            self.c_data_sites.is_some(),
            self.imports.is_some(),
            self.provider_index.is_some(),
            self.bindgen_uses.is_some(),
            self.kernel_type_roots.is_some(),
            self.modules.is_some(),
            self.params.is_some(),
            self.crates.is_some(),
            self.glue.is_some(),
            self.hook_sites.is_some(),
            self.abi.is_some(),
            self.path_attrs.is_some(),
            self.trace_decls.is_some(),
            self.facade_uses.is_some(),
            self.facade_table.is_some(),
        ];
        FACT_KINDS
            .iter()
            .zip(present)
            .filter(|(_, present)| !present)
            .map(|(kind, _)| *kind)
            .collect()
    }
}

/// One kind of fact: complete, or unreadable with why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
pub enum Fact<T> {
    Complete { value: T },
    Unreadable { chain: Vec<String> },
}

/// Unsafe sites per `.rs` file of the unit, files without sites included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsafeSites {
    pub files: Vec<UnsafeFile>,
    /// The file at which a source rule stopped the count (a finding of the
    /// `unsafe` gate); the files after it are not counted.
    #[serde(default)]
    pub stopped: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsafeFile {
    pub path: String,
    pub sites: Vec<UnsafeSite>,
    /// The lines of unsafe blocks and impls without a `// SAFETY:` comment.
    pub undocumented: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsafeSite {
    pub line: u32,
    /// `unsafe`, `no_mangle`, `export_name`, `link_section`, `allow` or
    /// `expect`.
    pub token: String,
}

/// Paths of one kind per `.rs` file of the unit, files without any
/// included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathSites {
    pub files: Vec<PathFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathFile {
    pub path: String,
    pub sites: Vec<Site>,
}

/// One path, at the line of its last segment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    pub line: u32,
    pub path: String,
}

/// The lunar macro style violations of the unit, in path order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroStyle {
    /// At most one per file.
    pub violations: Vec<StyleViolation>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StyleViolation {
    pub path: String,
    pub line: u32,
    /// Without the `<path>:<line>: ` that lunar puts in front.
    pub message: String,
}
