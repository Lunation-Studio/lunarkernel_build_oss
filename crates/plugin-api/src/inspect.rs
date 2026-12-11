// SPDX-License-Identifier: Apache-2.0
//! The `inspect` stage of build hooks: the provider's plugin (`rust_runtime`
//! of the provider's `[provides]`) reads copies of the objects that a build
//! compiled for the features in the runtime's scope, before they are
//! stripped, and reports facts and findings about them; lunar keeps every
//! judgment.
//!
//! lunar copies the objects of each unit, the image `vmlinux` and the
//! DWARF text that the pinned `llvm-dwarfdump` printed for the copies into
//! [`INSPECT_INPUT_DIR`] (read-only in the sandbox), writes an
//! [`InspectContext`] to `context.json` in the run directory and to stdin,
//! and reads the [`InspectResult`] the entry writes to `result.json` there.
//! Exit 0 means the result is there to read; 4 means the plugin cannot read
//! the context (such as another [`INSPECT_SCHEMA_VERSION`]); anything else
//! that the hook failed.
//!
//! A built unit is the object directory of one feature: a planned builtin
//! feature's `out/lunar/<id>` or a module's staging directory, with the
//! objects of its contributors and nested features in it. The image unit is
//! the linked `vmlinux`, once per build. Every finding of an inspect gate
//! fails the build.
//!
//! Readers of a context ignore fields they do not know; lunar rejects a
//! result with a field it does not know. The vendor plugin keeps a verbatim
//! copy of this file, so it depends on serde, the standard library, the
//! types of the crate root and those of `facts` alone.

use serde::{
    Deserialize,
    Serialize, //
};

use crate::facts::{
    ExportSignature,
    RustParam, //
};
use crate::{
    Fact,
    Failure,
    HookPlugin,
    HookRun,
    ObjectGlue,
    ScanRuntime,
    Stage, //
};

/// The `schema_version` of an inspect context and result; raised only when
/// the meaning of an existing field changes.
pub const INSPECT_SCHEMA_VERSION: u32 = 2;
/// Where the copied objects, the image and the DWARF text are inside the
/// sandbox.
pub const INSPECT_INPUT_DIR: &str = "/lunar/in";
/// The default time limit of an inspect run, in seconds; `timeout` of
/// plugin.toml overrides it.
pub const INSPECT_TIMEOUT: u64 = 600;
/// The most bytes of a `result.json`.
pub const INSPECT_RESULT_LIMIT: u64 = 16 << 20;
/// The most bytes of one finding message, one note or one link of a failure
/// chain.
pub const INSPECT_TEXT_LIMIT: usize = 64 << 10;

/// The kinds of facts every built unit's result carries, by their field
/// names in [`InspectFacts`].
pub const BUILT_FACT_KINDS: [&str; 6] = [
    "kcfi",
    "slot_records",
    "by_value_uses",
    "export_records",
    "export_markers",
    "glue_kcfi",
];

/// The kinds of facts the image unit's result carries.
pub const IMAGE_FACT_KINDS: [&str; 1] = ["legacy"];

/// `context.json` of an inspect run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InspectContext {
    /// [`INSPECT_SCHEMA_VERSION`]; a plugin that reads another one exits 4.
    pub schema_version: u32,
    /// Always [`Stage::Inspect`].
    pub stage: Stage,
    pub plugin: HookPlugin,
    pub run: HookRun,
    pub runtime: ScanRuntime,
    /// Which pass of the build the units come from.
    pub mode: InspectMode,
    /// The inspect gates the plugin answers, in the order of its lock row
    /// (of its plugin.toml for a working tree).
    pub gates: Vec<String>,
    /// The copy of the linked image, relative to [`INSPECT_INPUT_DIR`]
    /// (`kernel/vmlinux`): the C functions that the kCFI checks compare
    /// with are in it.
    pub vmlinux: String,
    /// The units, by `id`.
    pub units: Vec<InspectUnit>,
}

/// A pass of the build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InspectMode {
    /// After the first image: the builtin features and the image.
    #[default]
    Builtin,
    /// After one module is built, before it is stripped and signed.
    Module,
}

/// What one unit is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitKind {
    /// The object directory of one feature.
    #[default]
    Built,
    /// The linked image, [`InspectContext::vmlinux`].
    Image,
}

/// One unit to inspect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectUnit {
    /// The feature ID of a built unit; `image` for the image unit.
    pub id: String,
    pub kind: UnitKind,
    /// The copy of the unit's object directory, relative to
    /// [`INSPECT_INPUT_DIR`] (`units/<n>`); empty for the image unit.
    #[serde(default)]
    pub dir: String,
    /// Every `.o` and `.ko` file below the object directory, relative to
    /// `dir`, in path order; empty when the directory does not exist.
    #[serde(default)]
    pub objects: Vec<String>,
    /// The feature's objects as lunar resolved them; `None` for the image
    /// unit.
    #[serde(default)]
    pub build: Option<InspectBuild>,
    /// Whether the unit's feature provides the Rust runtime.
    #[serde(default)]
    pub provider: bool,
    /// The DWARF text of each `.o` of `objects` that defines a symbol with a
    /// prefix of the lock row's `dwarf.symbols`, in path order.
    #[serde(default)]
    pub dwarf: Vec<DwarfText>,
}

/// The objects of a feature's build description.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectBuild {
    pub objects: Vec<InspectObject>,
}

/// One object of a build description.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectObject {
    /// The object name, without `.o`.
    pub name: String,
    /// Its sources and those of its parts, Rust roots by their staged names,
    /// in build order.
    pub sources: Vec<String>,
    /// The `.gen.c` files that generate added to the object, relative to the
    /// feature's directory, in the order of its answer; empty when it added
    /// none.
    #[serde(default)]
    pub generated: Vec<String>,
    /// Whether the object has `glue = true`.
    #[serde(default)]
    pub glue: bool,
    /// Whether the object exports native exports of the feature, so that
    /// the C unit generated for them defines their export markers.
    #[serde(default)]
    pub exports: bool,
    /// The glue that lunar derived for a glue object; `None` for any other.
    #[serde(default)]
    pub derived_glue: Option<ObjectGlue>,
    /// The run-time parameters with a prefix and without a `#[cfg]` that the
    /// Rust sources of a glue object declare, in source order; empty for any
    /// other object.
    #[serde(default)]
    pub params: Vec<RustParam>,
}

/// The DWARF text of one object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DwarfText {
    /// The object, as in [`InspectUnit::objects`].
    pub object: String,
    /// The `llvm-dwarfdump --debug-info` output for its copy, relative to
    /// [`INSPECT_INPUT_DIR`] (`dwarf/<n>/<object>.txt`).
    pub text: String,
}

/// `result.json` of an inspect run: one entry per unit of the context, each
/// with one entry per gate of the unit's kind and every kind of fact of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectResult {
    pub schema_version: u32,
    pub units: Vec<InspectUnitResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectUnitResult {
    /// The [`InspectUnit::id`].
    pub id: String,
    pub gates: Vec<InspectGate>,
    pub facts: InspectFacts,
    /// What the gates checked, for the build log.
    #[serde(default)]
    pub notes: Vec<InspectNote>,
}

/// What one gate found in one unit: findings, or a failure. A finding
/// fails the build as a failure does.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectGate {
    pub gate: String,
    #[serde(default)]
    pub findings: Vec<InspectFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// A problem with one of the gate's codes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectFinding {
    pub code: String,
    /// An object of the unit's `objects`; `None` for the unit itself.
    #[serde(default)]
    pub object: Option<String>,
    pub message: String,
}

/// One line of what a gate checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectNote {
    /// The gate that checked it.
    pub gate: String,
    /// An object of the unit's `objects` that the line is about; lunar puts
    /// the object's path in the build in front of the text.
    #[serde(default)]
    pub object: Option<String>,
    pub text: String,
}

/// The facts of one unit. A built unit has `kcfi`, `slot_records`,
/// `by_value_uses`, `export_records`, `export_markers` and `glue_kcfi`; the
/// image unit has `legacy`; a missing kind makes lunar treat the result as
/// malformed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kcfi: Option<Fact<KcfiChecks>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_records: Option<Fact<SlotRecords>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_value_uses: Option<Fact<ByValueUses>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_records: Option<Fact<ExportRecords>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_markers: Option<Fact<ExportMarkers>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glue_kcfi: Option<Fact<GlueKcfi>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy: Option<Fact<LegacyList>>,
}

impl InspectFacts {
    /// The kinds of `kinds` that are missing.
    pub fn missing(&self, kinds: &[&'static str]) -> Vec<&'static str> {
        kinds
            .iter()
            .copied()
            .filter(|kind| match *kind {
                "kcfi" => self.kcfi.is_none(),
                "slot_records" => self.slot_records.is_none(),
                "by_value_uses" => self.by_value_uses.is_none(),
                "export_records" => self.export_records.is_none(),
                "export_markers" => self.export_markers.is_none(),
                "glue_kcfi" => self.glue_kcfi.is_none(),
                "legacy" => self.legacy.is_none(),
                _ => true,
            })
            .collect()
    }

    /// The kinds that a unit of `kind` has.
    pub fn kinds(kind: UnitKind) -> &'static [&'static str] {
        match kind {
            UnitKind::Built => &BUILT_FACT_KINDS,
            UnitKind::Image => &IMAGE_FACT_KINDS,
        }
    }
}

/// The kCFI checks of the hook records of a built unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KcfiChecks {
    /// The probe and parameter definitions whose kCFI hash was checked, one
    /// per definition, in object order.
    pub probes: Vec<String>,
}

/// The slot records of the objects of a built unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotRecords {
    /// Each object with records, in path order.
    pub objects: Vec<ObjectSlots>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectSlots {
    /// As in [`InspectUnit::objects`].
    pub object: String,
    /// The text of each record, in section order, empty ones left out.
    pub records: Vec<String>,
}

/// The places where a C/Rust pair passes an aggregate by value, which only
/// lunar may approve, and the objects whose pairs the signature gate read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByValueUses {
    /// Each object of the unit's [`InspectUnit::dwarf`] whose DWARF text
    /// the signature gate read, in that order; lunar requires every one.
    pub objects: Vec<String>,
    pub uses: Vec<ByValueUse>,
}

/// One parameter or return type of a pair, passed by value, where the C or
/// the Rust side is an aggregate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByValueUse {
    pub call: CallKind,
    /// The pair and position, such as `hook x parameter 2` or
    /// `export y (z) return type callback parameter 1`.
    pub at: String,
    pub c: ValueType,
    pub rust: ValueType,
    /// How the type reads in a message.
    pub c_text: String,
    pub rust_text: String,
}

/// How a pair is called.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallKind {
    /// Directly, by name.
    #[default]
    Direct,
    /// Through a function pointer.
    Indirect,
}

/// One side of a [`ByValueUse`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueType {
    pub kind: ValueKind,
    /// The type's name as the DWARF text has it; empty when it has none.
    #[serde(default)]
    pub name: String,
    /// Its size in bytes, when the DWARF text has one.
    #[serde(default)]
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueKind {
    #[default]
    Struct,
    Union,
    Array,
    /// Not an aggregate.
    Other,
}

/// The native export records of the Rust roots of a built unit, as the
/// objects hold them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRecords {
    /// The object of each Rust root of the build description, `<root>.o`
    /// relative to the unit's directory, in build order; empty when an
    /// object of the feature has glue. lunar requires every one.
    pub objects: Vec<String>,
    /// The records of those objects, in object and section order.
    pub records: Vec<ExportRecord>,
}

/// One native export record of an object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRecord {
    /// The object that holds it, one of [`ExportRecords::objects`].
    pub object: String,
    pub name: String,
    pub gpl: bool,
    /// Empty without a namespace.
    pub namespace: String,
    /// The `#[crc_pin]`; empty without one.
    pub pin: String,
    pub signature: ExportSignature,
}

/// The export markers that the generated C units of a built unit define;
/// lunar joins the names of all entries of one object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportMarkers {
    /// One entry for each file of [`InspectObject::generated`] of each object
    /// that exports native exports and each glue object, in build order and
    /// then in the order of `generated`.
    pub objects: Vec<ObjectMarkers>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectMarkers {
    /// The object of the build description ([`InspectObject::name`]).
    pub object: String,
    /// [`Generated::Glue`] for a glue object, else [`Generated::Native`].
    pub kind: Generated,
    /// The object of one file of the object's [`InspectObject::generated`],
    /// `<stem>.o` for `<stem>.c`, as in [`InspectUnit::objects`].
    pub file: String,
    /// The names of the markers it defines, without `__export_symbol_`, in
    /// name order; empty when it defines none.
    pub names: Vec<String>,
}

/// The kind of object that a generated C unit was added to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Generated {
    /// An object with native exports.
    #[default]
    Native,
    /// A glue object.
    Glue,
}

/// The kCFI readings of the functions generated for the glue objects of a
/// built unit, which lunar holds against `abi/expected-glue.kcfi`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueKcfi {
    /// One entry for each glue object, in build order.
    pub owners: Vec<GlueOwner>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueOwner {
    /// The glue object ([`InspectObject::name`]).
    pub owner: String,
    /// The functions the glue generates and the native functions it names,
    /// whose kCFI the plugin read, in name order.
    pub names: Vec<String>,
    /// The targets of each indirect call of the glue, by caller, in name
    /// order.
    pub indirect: Vec<IndirectCall>,
    /// What the plugin read of each of `names` that the objects define:
    /// from the glue unit's object, then from the Rust object.
    pub functions: Vec<GlueFunction>,
    /// Every checked indirect branch of the glue unit's object, in section
    /// and offset order.
    pub branches: Vec<Branch>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndirectCall {
    pub name: String,
    pub targets: Vec<String>,
}

/// One function as the arm64 kCFI decoder reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlueFunction {
    pub name: String,
    pub section: String,
    /// Its entry, as an offset in the section.
    pub offset: u64,
    /// The kCFI type hash in front of it; `None` when it has none.
    #[serde(default)]
    pub prefix_hash: Option<u32>,
    /// Its checked indirect calls, in offset order.
    pub calls: Vec<CheckedCall>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckedCall {
    /// The offset of the branch from the function's entry.
    pub offset: u64,
    /// The kCFI type hash the call checks.
    pub hash: u32,
}

/// A checked indirect branch: its section and offset in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    pub section: String,
    pub offset: u64,
}

/// The legacy export list of the image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "list", rename_all = "lowercase", deny_unknown_fields)]
pub enum LegacyList {
    /// The image has no list.
    #[default]
    Absent,
    /// The entries, in link order, repeated ones kept.
    Present { entries: Vec<LegacyEntry> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyEntry {
    pub symbol: String,
    pub module: String,
}
