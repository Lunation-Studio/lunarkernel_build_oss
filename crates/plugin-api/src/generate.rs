// SPDX-License-Identifier: Apache-2.0
//! The `generate` stage of build hooks: the provider's plugin (`rust_runtime`
//! of the provider's `[provides]`) renders the text of the files that
//! staging generates for the features that lunar stages; lunar keeps every
//! judgment and does every write.
//!
//! lunar judges each feature in its staged copy first (the native exports
//! and their baselines, the object glue, the trace declarations, the
//! extension layout) and hands the plugin the requests it judged, one
//! [`GenerateUnit`] each, in a [`GenerateContext`] written to
//! `context.json` in the run directory and to stdin. The plugin reads no
//! file: everything it renders is in the context. It writes a
//! [`GenerateResult`] to `result.json` in the run directory: per unit the
//! files to create, the text to append to staged sources, where the created
//! sources go among the objects' sources, the include directories they
//! need and, for the runtime unit, the extension layout. Exit 0 means the
//! result is there to read; 4 means the plugin cannot read the context
//! (such as another [`GENERATE_SCHEMA_VERSION`]); anything else that the
//! hook failed.
//!
//! Readers of a context ignore fields they do not know; lunar rejects a
//! result with a field it does not know. The vendor plugin keeps a verbatim
//! copy of this file, so it depends on serde, the standard library and
//! [`crate::facts`] alone.

use serde::{
    Deserialize,
    Serialize, //
};

pub use crate::facts::{
    Export,
    ExportVar,
    GlueArg,
    TraceSystem, //
};
use crate::{
    HookPlugin,
    HookRun,
    ScanRuntime,
    Stage, //
};

/// The `schema_version` of a generate context and result; raised only
/// when the meaning of an existing field changes, or when a plugin that
/// ignores a new field would render wrong files: 2 since the `vars` of a
/// [`NativeRequest`], whose C storage a plugin that ignores them would
/// leave out.
pub const GENERATE_SCHEMA_VERSION: u32 = 2;
/// The default time limit of a generate run, in seconds; `timeout` of
/// plugin.toml overrides it.
pub const GENERATE_TIMEOUT: u64 = 600;
/// The most bytes of a `result.json`.
pub const GENERATE_RESULT_LIMIT: u64 = 16 << 20;
/// The most bytes of one text of a result (a file, a suffix or a link of a
/// failure chain); each text is UTF-8 without NUL.
pub const GENERATE_TEXT_LIMIT: usize = 4 << 20;

/// `context.json` of a generate run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerateContext {
    /// [`GENERATE_SCHEMA_VERSION`]; a plugin that reads another one exits 4.
    pub schema_version: u32,
    /// Always [`Stage::Generate`].
    pub stage: Stage,
    pub plugin: HookPlugin,
    pub run: HookRun,
    pub runtime: ScanRuntime,
    /// The comment text that every generated file carries.
    pub marker: String,
    /// Which staging pass the units come from.
    pub mode: GenerateMode,
    /// The units, by `id`; a feature has no unit when it has nothing to
    /// generate.
    pub units: Vec<GenerateUnit>,
}

/// A staging pass, or the mode a feature is planned in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerateMode {
    /// The builtin features, staged in the kernel tree.
    #[default]
    Builtin,
    /// The module features, staged for the module build.
    Module,
}

/// One feature, or the runtime's extension layout, to render.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerateUnit {
    /// The feature ID; for the runtime unit, the runtime provider's.
    pub id: String,
    pub vendor: String,
    pub request: GenerateRequest,
}

/// What lunar asks the plugin to render, by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum GenerateRequest {
    /// The generated sources of a staged feature.
    Feature(FeatureRequest),
    /// The extension layout of the build.
    Runtime(RuntimeRequest),
}

/// The judged requests of one staged feature. Paths are relative to the
/// staged feature directory and name the Rust roots by their staged names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeatureRequest {
    /// Every object of the feature in manifest order, with the sources it
    /// has before anything is generated.
    pub objects: Vec<GenerateObject>,
    /// The native exports, one entry per exporting object in object order.
    #[serde(default)]
    pub native: Vec<NativeRequest>,
    /// The glue of each object with `glue = true`, in object order.
    #[serde(default)]
    pub glue: Vec<GlueRequest>,
    /// The bindgen input that declares the glue helpers; `None` without
    /// helpers.
    #[serde(default)]
    pub helper_header: Option<HelperHeader>,
    /// The trace systems, in the order of their files.
    #[serde(default)]
    pub traces: Vec<TraceRequest>,
}

/// An object of a staged feature.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerateObject {
    pub name: String,
    pub sources: Vec<String>,
}

/// The native exports of one object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRequest {
    pub object: String,
    /// The object's Rust root, which the Rust types of the exports are
    /// appended to.
    pub root: String,
    /// The headers the C definitions include, in include order.
    pub headers: Vec<String>,
    /// In name order.
    pub exports: Vec<NativeExport>,
    /// The `lunar::export_var!` entries the object exports, whose C storage
    /// the C definitions hold, in symbol order; written only when there is
    /// one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<ExportVar>,
}

/// One native export, derived and checked against its baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeExport {
    pub export: Export,
    /// The Rust parameter names, which name the C parameters too.
    pub args: Vec<String>,
}

/// The glue of one object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GlueRequest {
    pub object: String,
    pub glue: ObjectGlue,
}

/// The bindgen input of a feature whose glue defines helpers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperHeader {
    /// The `[rust.bindgen]` header, relative to the feature.
    pub bindgen_header: String,
    /// The helpers of every glue object of the feature.
    pub helpers: Vec<Helper>,
}

/// The trace system that one staged Rust file declares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRequest {
    /// The file, which the Rust types of its events are appended to.
    pub path: String,
    pub system: TraceSystem,
}

/// The extension layout of a build, placed by lunar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeRequest {
    /// The layout hash.
    pub hash: String,
    /// The size and alignment of each kind's whole area.
    pub totals: ExtTotals,
    /// The planned features that declare `[ext]`, sorted by ID.
    pub features: Vec<ExtFeature>,
    /// Whether the runtime provider is a builtin feature of this build:
    /// only then is the layout's Rust module staged.
    pub provider_builtin: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtTotals {
    pub task: ExtTotal,
    pub signal: ExtTotal,
    pub rq: ExtTotal,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtTotal {
    pub size: u64,
    pub align: u64,
}

/// A planned feature that declares `[ext]`, with its placed areas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtFeature {
    pub id: String,
    /// The ID with `/`, `-` and `.` replaced by `_`.
    pub c_name: String,
    pub mode: GenerateMode,
    /// The module objects of a module-mode feature, in declaration order.
    #[serde(default)]
    pub modules: Vec<String>,
    /// The Kconfig symbol of the feature's `enable` option, without
    /// `CONFIG_`.
    #[serde(default)]
    pub enable: Option<String>,
    #[serde(default)]
    pub task: Option<ExtArea>,
    #[serde(default)]
    pub signal: Option<ExtArea>,
    #[serde(default)]
    pub rq: Option<ExtArea>,
}

/// One placed area.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtArea {
    /// The offset in the kind's whole area.
    pub off: u64,
    pub size: u64,
    pub align: u64,
    pub fork: bool,
    pub exec: bool,
    pub free: bool,
    /// The area starts with the pointer of the task's owned value.
    pub owned: bool,
}

// Object glue, as lunar derives it from the feature's Rust sources and C
// headers.

/// The glue of an object: one C unit, which the build puts right before
/// the object's Rust source in a mixed C/Rust object and after it in a
/// Rust object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectGlue {
    /// The entries in the order of the unit.
    pub entries: Vec<DerivedEntry>,
    /// The feature's `LUNAR_RUST_HELPER` functions, in name order: the unit
    /// defines them with external linkage.
    #[serde(default)]
    pub helpers: Vec<Helper>,
}

/// A function that a feature header defines after `LUNAR_RUST_HELPER`:
/// `static inline` in C files, defined with external linkage in the glue
/// unit for Rust to call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Helper {
    pub name: String,
    /// The definition before its body, without the marker, whitespace
    /// collapsed: `int name(int a)`.
    pub prototype: String,
    /// The header that defines it, relative to the feature.
    pub header: String,
}

/// A derived glue entry with the feature header that declares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedEntry {
    pub entry: GlueEntry,
    /// The header (relative to the feature) whose declaration the entry
    /// takes; `None` for an entry that takes none, such as the storage
    /// macros.
    #[serde(default)]
    pub header: Option<String>,
    /// A second header the generated C needs: the one that declares the
    /// Rust target of a `#[lunar::c_fn]` callback, which the trampoline calls.
    #[serde(default)]
    pub target_header: Option<String>,
}

/// Where the storage of a `data` declaration must be, from the qualifiers
/// written in the declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataPlacement {
    /// No qualifier: `.bss` or `.data`.
    Writable,
    /// `__read_mostly`: `.data..read_mostly`.
    ReadMostly,
    /// `const` on the object itself: `.rodata`.
    Rodata,
    /// `DECLARE_PER_CPU(type, name)`: `.data..percpu`.
    Percpu,
}

/// A parsed `data` declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDeclaration {
    pub name: String,
    /// The type without the name (`unsigned int[2]`).
    pub c_type: String,
    pub placement: DataPlacement,
}

/// One declaration of a glue unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GlueEntry {
    /// `#[lunar::export(c_header)]`.
    Export {
        prototype: String,
        gpl: bool,
        namespace: String,
    },
    /// `#[lunar::hook]` with an abi or catalogue form.
    Hook {
        hook: String,
        prototype: String,
    },
    /// `#[lunar::c_fn]`.
    Callback {
        prototype: String,
        target: String,
        #[serde(default)]
        args: Option<Vec<GlueArg>>,
    },
    /// A `#[no_mangle]` function that a feature header declares.
    Native {
        prototype: String,
    },
    /// A `rust_do_trace_<event>` bridge that the Rust sources name.
    Trace {
        event: String,
        prototype: String,
    },
    /// A glue entry of `lunar::indirect_call!`.
    Indirect {
        prototype: String,
        #[serde(default)]
        args: Option<Vec<GlueArg>>,
        targets: Vec<String>,
    },
    Srcu {
        name: String,
    },
    AtomicNotifierHead {
        name: String,
    },
    PercpuSpinlock {
        name: String,
    },
    PercpuRwlock {
        name: String,
    },
    /// A `#[no_mangle]` object that a feature header declares: the
    /// generated C records its size and alignment for the ELF gate.
    /// `export` is `Some(gpl)` for an exported object.
    Declared {
        data: DataDeclaration,
        #[serde(default)]
        export: Option<bool>,
    },
}

/// `result.json` of a generate run: one entry per unit of the context.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateResult {
    pub schema_version: u32,
    pub units: Vec<GenerateUnitResult>,
}

/// What the plugin rendered for one unit, or why it could not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateUnitResult {
    /// The [`GenerateUnit::id`].
    pub id: String,
    /// The files to create, relative to the staged feature directory; none
    /// of them exists.
    #[serde(default)]
    pub files: Vec<GeneratedFile>,
    /// The text to append to staged sources the request names, relative to
    /// the staged feature directory: only the suffix.
    #[serde(default)]
    pub append: Vec<GeneratedFile>,
    /// Where created C files go among the sources of the feature's
    /// objects, applied in order.
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(default)]
    pub flags: GeneratedFlags,
    /// The extension layout, for the runtime unit only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeFiles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<GenerateFailure>,
}

/// A path and its text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedFile {
    pub path: String,
    pub text: String,
}

/// A created C file that goes into the sources of an object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub object: String,
    /// A `.gen.c` file of the unit's `files`.
    pub file: String,
    /// Where it goes in the object's sources as they are when the member
    /// is applied: the members before it already applied.
    pub index: u32,
}

/// The build flags of the feature that the created files need.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedFlags {
    /// Include directories, relative to the feature; lunar adds each one
    /// the feature does not list yet, in order.
    #[serde(default)]
    pub local_include_dirs: Vec<String>,
}

/// The extension layout files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFiles {
    /// The C header of the kernel tree.
    pub ext_layout_h: String,
    /// The Rust module of the runtime provider, exactly when the request
    /// has `provider_builtin`.
    #[serde(default)]
    pub ext_layout_rs: Option<String>,
}

/// Why the plugin could not render a unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateFailure {
    pub kind: GenerateFailureKind,
    /// The error and its causes, outermost first; never empty.
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerateFailureKind {
    /// The request is not what the plugin can render.
    #[default]
    Malformed,
    /// The plugin failed.
    Internal,
}
