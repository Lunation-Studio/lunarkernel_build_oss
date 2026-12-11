// SPDX-License-Identifier: Apache-2.0
//! The source facts of the `scan` stage: what the plugin reads from lunar's
//! Rust conventions in the copied sources of a unit, as data. A fact says
//! what a source writes, never whether that is right: lunar keeps every
//! judgment, and takes the file, line and first occurrence it needs from the
//! fact.
//!
//! Paths are relative to the unit's directory and lines count from 1; a
//! line is `Option<u32>` only where a construct can have no source line.
//! Ordered collections are lists in the order the plugin met their items;
//! maps are used only where lunar looks values up by name.
//!
//! Two listing rules apply to the facts kept per file:
//! - **every file**: one entry per copied file of the kind's extension (the
//!   unit's `files` without its `unread` ones), in the unit's order, empty
//!   entries included;
//! - **sparse**: only the files with something to report, in the unit's
//!   order, each at most once.
//!
//! The scan module (`scan.rs`) re-exports these types, and the vendor plugin
//! keeps a verbatim copy of this file next to its copy of that module, so it
//! depends on serde and the standard library alone.

use std::collections::{
    BTreeMap,
    BTreeSet, //
};

use serde::{
    Deserialize,
    Serialize, //
};

/// An `Option` field that the answer must write, as `null` when it has no
/// value: serde takes a left-out `Option` field for `None` otherwise, and
/// an answer that leaves one out would under-report without breaking the
/// protocol.
fn written<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// What one reader rule made of one construct: its value, or lunar's error
/// about it (without a path; lunar puts the path in front).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
pub enum Parsed<T> {
    Ok { value: T },
    Error { message: String },
}

// Native exports, bridges and the names of Rust roots.

/// Fact `native_exports`: the `#[lunar::export]` items of every copied `.rs`
/// file (every file), and for each Rust root of the unit's context the names
/// it defines and the native exports derived in them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeExports {
    pub files: Vec<ExportFile>,
    /// One per Rust root of the context, in its order.
    pub roots: Vec<ExportRoot>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportFile {
    pub path: String,
    /// Each `#[lunar::export]` whose hidden declaration lowers, in token
    /// order.
    pub items: Vec<ExportItem>,
    /// Each `#[lunar::export]` or `#[lunar::hook]` read as an object glue
    /// bridge, in token order, up to and including the first error.
    pub bridges: Vec<Parsed<RustBridge>>,
    /// Each entry of the `lunar::export_var!` blocks, in token order;
    /// written only when there is one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<ExportVarSite>,
}

/// One `lunar::export_var!` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportVarSite {
    /// The line of the entry's name.
    pub line: u32,
    pub var: Parsed<ExportVar>,
}

/// A C data export that `lunar::export_var!` declares: the build generates
/// its C storage and export in the native export unit of its object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportVar {
    /// `symbol`: the C name.
    pub symbol: String,
    /// The Rust type: `bool`, `i32`, `u32`, `isize` or `usize`.
    pub rust: String,
    /// The C type token of the storage: `bool`, `int`, `uint`, `long` or
    /// `ulong`.
    pub c: String,
    /// `gpl: true`.
    pub gpl: bool,
    /// `namespace`; empty without one.
    pub namespace: String,
    /// `crc_pin`; empty without one.
    pub pin: String,
    /// The C initializer of `default`: a decimal integer, `true` or
    /// `false`; `None` without one (the storage starts at zero).
    #[serde(default)]
    pub default: Option<String>,
}

/// One `#[lunar::export]` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "lowercase", deny_unknown_fields)]
pub enum ExportItem {
    /// A native export: no `#[c_header]`.
    Native { declared: Parsed<Declared> },
    /// A `#[c_header]` bridge.
    Bridge {
        /// Why the bridge is not one lunar accepts, when it is not.
        #[serde(default)]
        invalid: Option<String>,
        /// Its Rust name and its C name.
        name: Parsed<BridgeName>,
        /// With `name` read: the signature of its Rust function.
        #[serde(default)]
        signature: Option<Parsed<ImportSignature>>,
    },
}

/// The names of a `#[c_header]` bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeName {
    pub name: String,
    /// The `as` name, or the name.
    pub alias: String,
}

/// An object glue bridge of a Rust source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustBridge {
    /// `lunar_rust_export_<id>` or `lunar_rust_vh_<id>`.
    pub symbol: String,
    /// The vendor hook of a `#[lunar::hook]` bridge.
    #[serde(default)]
    pub hook: Option<String>,
}

/// A native export as its source declares it, before the derivation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub name: String,
    pub gpl: bool,
    pub namespace: String,
    pub pin: String,
    pub signature: ExportSignature,
    /// The Rust parameter names, which name the C parameters too.
    pub args: Vec<String>,
}

/// The canonical signature of a native export: what its object record
/// holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportSignature {
    pub params: Vec<Typed>,
    pub ret: Typed,
}

/// One Rust type of a native export signature with its C override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Typed {
    /// `#[c_type]` of a parameter or `#[c_return]` of the export,
    /// normalized.
    #[serde(default)]
    pub c: Option<String>,
    /// The Rust type, its tokens joined by single spaces; empty for no
    /// return type.
    pub rust: String,
}

/// A native export: its identity and canonical Rust signature, the C
/// prototype derived from that signature and the Rust types of the
/// generated ABI assertion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Export {
    pub name: String,
    pub gpl: bool,
    pub namespace: String,
    pub pin: String,
    pub signature: ExportSignature,
    /// The C return type.
    pub ret: String,
    /// The C parameter types.
    pub params: Vec<String>,
    pub rust_args: Vec<String>,
    pub rust_ret: String,
}

/// The Rust names a root defines, which the derivation resolves by name:
/// struct tags, aliases and `use` imports at module level, from the root
/// and the module files it reaches with `mod` and literal `include!`; for
/// the derivation, plus the struct tags that `[rust.bindgen]` generates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Names {
    pub structs: BTreeSet<String>,
    pub aliases: BTreeMap<String, BTreeSet<Vec<String>>>,
    pub uses: BTreeMap<String, BTreeSet<Vec<String>>>,
}

/// One Rust root of the context with its names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRoot {
    /// The root, as the context lists it.
    pub root: String,
    /// The names the root and the module files it reaches define, without
    /// the context's bindgen types.
    pub names: Names,
    /// Every native export of `files` whose declaration reads, derived in
    /// these names and the struct tags of the context's bindgen types, in
    /// the order of `files` and their items.
    pub exports: Vec<RootExport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootExport {
    pub name: String,
    pub export: Parsed<Export>,
}

/// Fact `header_refs`: the `lunar::export_headers!` lists of every copied
/// `.rs` file (every file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderRefs {
    pub files: Vec<HeaderFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderFile {
    pub path: String,
    /// One list per invocation, in order.
    pub lists: Parsed<Vec<Vec<HeaderRef>>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderRef {
    pub header: String,
    /// The first line of the comment-blanked file that holds the header in
    /// quotes; `None` when none does (the literal is raw or escaped).
    #[serde(default)]
    pub line: Option<u32>,
}

/// Fact `c_data_sites`: the `LUNAR_RUST_EXPORT_VAR*` definitions of every
/// copied `.c` file (every file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CDataSites {
    pub files: Vec<CDataFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CDataFile {
    pub path: String,
    /// In text order.
    pub sites: Vec<CDataSite>,
}

/// A `LUNAR_RUST_EXPORT_VAR*(type, name, ...)` definition of a C data
/// export.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CDataSite {
    pub name: String,
    /// The type token: `bool`, `int`, `uint`, `long` or `ulong`.
    pub ty: String,
    /// Its size on arm64; `None` for a type outside that sealed set.
    #[serde(default)]
    pub size: Option<u64>,
    pub line: u32,
}

// Imports and what providers define.

/// Fact `imports`: the `lunar::import!` blocks and bare `extern` blocks of
/// every copied `.rs` file (every file).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Imports {
    pub files: Vec<ImportFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportFile {
    pub path: String,
    /// The line of each bare `extern` block, in token order.
    pub bare_externs: Vec<u32>,
    /// In token order.
    pub imports: Vec<ImportSite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSite {
    pub line: u32,
    pub import: Parsed<Import>,
}

/// One `lunar::import!` block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    /// The feature it imports from.
    pub provider: String,
    pub stock: bool,
    pub items: Vec<ImportItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportItem {
    pub name: String,
    pub links: Vec<String>,
    /// `None` for data.
    #[serde(default)]
    pub signature: Option<ImportSignature>,
}

/// A function signature, its types canonical.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSignature {
    pub params: Vec<String>,
    pub ret: String,
}

/// Fact `provider_index`: what every copied `.rs` file (every file) defines
/// for the features that import from the unit. Files that are no import
/// source (below `patches/`, generated bindings) are listed empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderIndex {
    pub files: Vec<ProviderFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderFile {
    pub path: String,
    /// The `symbol`s of `params!` first, then the `lunar::export_var!`
    /// symbols and the `#[no_mangle]` and `#[export_name]` items in token
    /// order; a later entry of a name replaces an earlier one.
    pub defined: Vec<Defined>,
    /// The exports of the file in item order, each with the signature an
    /// import must have.
    pub exports: Vec<ProvidedExport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defined {
    pub name: String,
    pub kind: DefinedKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefinedKind {
    #[default]
    Data,
    Function,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedExport {
    pub name: String,
    /// The C name of a `#[c_header]` bridge when it differs from `name`;
    /// lunar enters it too when the export golden lists it.
    #[serde(default)]
    pub alias: Option<String>,
    pub signature: Parsed<ImportSignature>,
}

// The uses of the generated bindings.

/// Fact `bindgen_uses`: what the Rust sources of the unit (outside
/// `patches/`, without the generated bindings) take from the bindgen output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputUses {
    /// The names taken from the output, each `true` when the sources call
    /// it: the last segment of a path through a module of `modules`, and the
    /// leaf of a `use` below one.
    pub names: BTreeMap<String, bool>,
    /// The names among `names` that stand where a type stands.
    pub types: BTreeSet<String>,
    /// The names the Rust sources define (functions, statics, constants,
    /// types, traits and modules) and those the module that includes the
    /// output imports itself: Rust's, not the output's.
    pub defined: BTreeSet<String>,
    /// The modules that include the output and every name a `use` binds to
    /// it, in any file.
    pub modules: BTreeSet<String>,
}

/// Fact `kernel_type_roots`: the kernel type names the Rust sources of the
/// unit use, before lunar knows the names of its own bindings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelTypeRoots {
    /// Every copied `.rs` file without a path component that starts with
    /// `.` (every file of that set), `patches/` and generated bindings
    /// included.
    pub files: Vec<RootUses>,
    pub rust_values: BTreeSet<String>,
    pub rust_types: BTreeSet<String>,
    /// The modules that include the bindgen output.
    pub include_modules: BTreeSet<String>,
    /// The names those modules define or import themselves.
    pub scope: BTreeSet<String>,
    /// The constant prefix of every identifier.
    pub prefixes: BTreeSet<String>,
    pub paths: BTreeSet<PathRoot>,
}

/// The kernel type uses of one file, without the part that depends on the
/// names of lunar's bindings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootUses {
    pub path: String,
    pub types: BTreeSet<String>,
    pub any: BTreeSet<String>,
    /// The names that are roots only through imports, before lunar's
    /// bindings are taken out.
    pub import_only: BTreeSet<String>,
    /// With a glob import of lunar's bindings and no include of the output:
    /// the bare names that lunar's bindings may hide.
    #[serde(default)]
    pub glob: Option<GlobUses>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobUses {
    pub any: BTreeSet<String>,
    pub types: BTreeSet<String>,
}

/// A path root: the segment before the leaf, and the leaf.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRoot {
    pub parent: String,
    pub leaf: String,
}

// Module names and module information.

/// Fact `modules`: the module macros of the copied `.rs` files (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustModules {
    pub files: Vec<ModuleFile>,
}

/// A file with a lunar module name or stated module information.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleFile {
    pub path: String,
    /// The first top-level, ungated, lunar-qualified module or driver macro
    /// with a literal `name:`.
    #[serde(default)]
    pub lunar_name: Option<ModuleName>,
    /// What the first top-level, ungated module or driver macro of any path
    /// states.
    pub stated: StatedModinfo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleName {
    pub name: String,
    pub line: u32,
}

/// The module information a source states; a field is `None` when it
/// states none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatedModinfo {
    #[serde(default)]
    pub name: Option<Stated<String>>,
    #[serde(default)]
    pub license: Option<Stated<String>>,
    #[serde(default)]
    pub authors: Option<Stated<Vec<String>>>,
    #[serde(default)]
    pub description: Option<Stated<String>>,
}

/// One value a source states, with where. `value` is `None` when the source
/// states it in a form that cannot be read without the compiler.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stated<T> {
    #[serde(default)]
    pub value: Option<T>,
    pub file: String,
    pub line: u32,
}

// Parameters and the files of each crate.

/// Fact `params`: the `params!` declarations of the copied `.rs` files
/// (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustParams {
    pub files: Vec<ParamFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamFile {
    pub path: String,
    /// The line of each top-level, ungated `params!` invocation, empty ones
    /// included, in order.
    pub blocks: Vec<u32>,
    /// The lines of the entries whose literal description holds NUL, in
    /// order.
    pub nul_descriptions: Vec<u32>,
    pub declared: Vec<RustParam>,
}

/// One parameter a `params!` entry declares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustParam {
    pub name: String,
    /// `None` for a callback parameter, whose type the code decides.
    #[serde(default)]
    pub kind: Option<ParamType>,
    /// The permission, when it is a literal.
    #[serde(default)]
    pub perm: Option<i64>,
    /// The permission as written, when it is not a literal.
    #[serde(default)]
    pub perm_unread: Option<String>,
    /// The default, when the source gives a plain scalar initializer.
    #[serde(default)]
    pub default: Option<ParamDefault>,
    /// The literal descriptions the source gives to this name.
    pub descriptions: Vec<String>,
    /// The type as the source writes it.
    pub written: String,
    pub line: u32,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub symbol: Option<String>,
    pub conditional: bool,
    /// Whether the entry declares an array (`[u32; 4]`); written only when true.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub array: bool,
}

/// The type of a run-time parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    Bool,
    Int,
    Uint,
    String,
    Enum,
}

/// The default of a Rust parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum ParamDefault {
    Bool(bool),
    Integer(i64),
    String(String),
}

/// Fact `crates`: the files each Rust root of the context reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustCrates {
    /// One per Rust root of the context, in its order.
    pub roots: Vec<CrateFiles>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrateFiles {
    pub root: String,
    /// The copied `.rs` files outside `patches/` that the root reaches, in
    /// visit order: the root itself first; none when the root is not there
    /// (not copied, not read or below `patches/`).
    pub files: Vec<String>,
}

// Object glue.

/// Fact `glue`: the glue macros of each glue root of the context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueScans {
    /// One per Rust root of the context that is a glue root, in its order.
    pub roots: Vec<GlueScan>,
    /// The glue macros written without their path, per copied `.rs` file
    /// (sparse).
    pub unqualified: Vec<GlueFileProblems>,
}

/// What the files a glue root reaches (`crates`) write.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueScan {
    pub root: String,
    pub definitions: BTreeMap<String, Vec<GlueSite>>,
    pub bridges: Vec<GlueBridge>,
    pub callbacks: Vec<GlueCallback>,
    pub indirect: Vec<GlueIndirect>,
    pub storage: Vec<GlueStorage>,
    pub traces: BTreeMap<String, Vec<GlueSite>>,
    /// Problems of the declarations, all `E-DECL`.
    pub problems: Vec<GlueProblem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueSite {
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueBridge {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub hook: Option<String>,
    pub site: GlueSite,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueCallback {
    pub c_name: String,
    pub target: String,
    pub site: GlueSite,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueIndirect {
    pub name: String,
    #[serde(default)]
    pub args: Option<Vec<GlueArg>>,
    pub targets: Vec<String>,
    pub site: GlueSite,
}

/// An argument of an indirect glue call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GlueArg {
    Parameter(String),
    Integer(i32),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueStorage {
    pub kind: GlueStorageKind,
    pub name: String,
    pub site: GlueSite,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlueStorageKind {
    #[default]
    Srcu,
    PercpuSpinlock,
    PercpuRwlock,
    AtomicNotifierHead,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueProblem {
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueFileProblems {
    pub path: String,
    pub problems: Vec<GlueProblem>,
}

// Hook registrations.

/// Fact `hook_sites`: the vendor hook registrations of the copied `.rs`,
/// `.c` and `.h` files outside `patches/` (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSites {
    pub files: Vec<HookFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookFile {
    pub path: String,
    /// In order: `#[lunar::hook]` attributes in a `.rs` file, the
    /// `LUNAR_RUST_[R]VH[_AS]` macros in a `.c` or `.h` file.
    pub sites: Vec<HookSite>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSite {
    pub line: u32,
    /// The full hook name, its prefix kept.
    pub hook: String,
    #[serde(default)]
    pub symbol: Option<String>,
    pub abi: bool,
    pub bridge: bool,
}

// The ABI surface.

/// Fact `abi`: the ABI surface nodes the Rust sources declare and the ABI
/// patterns the copied `.rs` files hold, outside `patches/` (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiFacts {
    pub files: Vec<AbiFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiFile {
    pub path: String,
    /// Calls, then declaration macros, then ioctls.
    pub nodes: Vec<AbiSite>,
    /// The line of the first Rust ioctl handler.
    #[serde(default)]
    pub ioctl_handler: Option<u32>,
    /// The keys of lunar's ABI pattern table that the comment-blanked text
    /// hits, in the order of the table, each once: at the earliest hit of
    /// any of its patterns.
    pub patterns: Vec<AbiPattern>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiSite {
    pub line: u32,
    pub node: Node,
}

/// One node of the ABI surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub kind: String,
    pub path: String,
    pub mode: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiPattern {
    /// The key in lunar's table.
    pub key: String,
    /// The pattern of the key that hit.
    pub pattern: String,
    pub line: u32,
}

// Module paths.

/// Fact `path_attrs`: the `#[path]` attributes of the copied `.rs` files
/// (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathAttrs {
    pub files: Vec<PathAttrFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathAttrFile {
    pub path: String,
    pub attrs: Vec<PathAttr>,
}

/// One `path = "<literal>"` inside `#[..]` or `#![..]`, before
/// normalization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathAttr {
    pub line: u32,
    pub target: String,
    /// The name of the `mod` that follows.
    #[serde(default)]
    pub module: Option<String>,
}

// Trace declarations.

/// Fact `trace_decls`: the trace systems the copied `.rs` files declare
/// (sparse: the files that declare one or fail to).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceDecls {
    pub files: Vec<TraceFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceFile {
    pub path: String,
    pub parsed: TraceParse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
pub enum TraceParse {
    System {
        system: TraceSystem,
    },
    /// The error and its causes, outermost first.
    Error {
        chain: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceSystem {
    pub name: String,
    pub headers: Vec<String>,
    pub events: Vec<TraceEvent>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceEvent {
    pub name: String,
    pub args: Vec<TraceArgument>,
    pub fields: Vec<TraceField>,
    pub print: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceArgument {
    pub name: String,
    pub rust: String,
    pub c: String,
    pub raw: String,
    pub readers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceField {
    pub name: String,
    pub source: String,
    pub kind: TraceFieldKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum TraceFieldKind {
    Scalar { ty: String },
    Array { ty: String, len: u64 },
    String,
}

// The facade crates of the runtime.

/// Fact `facade_uses`: the paths into the runtime's crates that the copied
/// `.rs` files name (sparse).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacadeUses {
    pub files: Vec<FacadeFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacadeFile {
    pub path: String,
    /// The `cfg` predicates of the `mod` declarations on the least gated
    /// way from a Rust root of the context to the file; `None` (written as
    /// `null`, never left out) when no root reaches it.
    #[serde(deserialize_with = "written")]
    pub reach: Option<Vec<String>>,
    pub uses: Vec<FacadeUse>,
}

/// One path whose first segment is a crate of the runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacadeUse {
    pub line: u32,
    pub krate: String,
    /// The segment after the crate.
    pub item: String,
    /// The `cfg` predicates around the use, outermost first.
    pub gates: Vec<String>,
}

/// Fact `facade_table`: what each crate root of the runtime exposes under a
/// `cfg`; empty for any unit but the runtime provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacadeTable {
    pub items: Vec<FacadeItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacadeItem {
    pub krate: String,
    pub name: String,
    pub kind: FacadeKind,
    /// The `cfg` the item is exposed under; `None` (written as `null`,
    /// never left out) without one.
    #[serde(deserialize_with = "written")]
    pub cfg: Option<String>,
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FacadeKind {
    #[default]
    Module,
    Macro,
    Reexport,
}
