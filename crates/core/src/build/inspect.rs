// SPDX-License-Identifier: Apache-2.0
//! The object checks of a build: the built units it hands to the runtime
//! provider's plugin (the `inspect` stage, [`crate::plugin::inspect`]), what
//! lunar reads itself, and the judgments of what the plugin reports.
//!
//! A built unit is the object directory of one planned feature with a
//! directory of its own: `out/lunar/<id>` of a builtin feature, after the
//! first image, or the staging directory of a module, after its make and
//! before it is stripped. A contributor has none: its objects are in its
//! host's. Its objects are every `.o` and `.ko` below the directory, nested
//! features included, in path order; none when the directory is missing.
//! The image unit (`vmlinux`) comes with the builtin units.
//!
//! lunar checks that every object of every unit is a little-endian 64-bit
//! arm64 ELF file. The units in the runtime's scope are copied for
//! the plugin, with the DWARF text that the pinned `llvm-dwarfdump`
//! prints for copies of `.o` files that define a symbol with a
//! prefix of `[inspect] dwarf` (the original is never handed to it). A
//! unit outside the scope is not handed to the plugin: lunar scans its
//! objects for the markers of `[inspect]`, and a marker is `E-VENDOR`
//! (its vendor uses the runtime's ABI without requiring the provider
//! directly). When no planned feature is in scope the plugin does not
//! run; with a runtime loaded, lunar scans every unit and the image for
//! the markers, and a marker is `E-PROV`. Without a runtime there is
//! nothing to look for.
//!
//! The judgments keep the envelopes of the gates that lunar ran itself
//! before: a signature finding is `kmi.signature_mismatch`, a hooks
//! finding `kmi.kcfi_mismatch`, at the feature; a gate that failed is
//! `runtime.failed` with the chain the plugin gave. lunar judges the
//! by-value aggregates of the signatures against the sizes it approves,
//! the slot records against `[kmi] slots`, the legacy export list
//! against the declarations, whether a unit needs objects, and, in the
//! export gate ([`crate::kmi::export_gate`]), the export records, export
//! markers and glue kCFI readings against the declarations and goldens.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use lunar_plugin_api::Fact;
use lunar_plugin_api::inspect::{
    CallKind, DwarfText, INSPECT_SCHEMA_VERSION, InspectBuild, InspectContext, InspectFinding,
    InspectMode, InspectObject, InspectUnit, LegacyList, UnitKind, ValueKind,
};

use crate::build::feature;
use crate::build::generate::Members;
use crate::build::problem::codes;
use crate::build::rust_runtime::{self, Runtime};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::progress;
use crate::kmi::export_gate::{self, ExportFacts};
use crate::kmi::legacy_symbol_gate::Entry;
use crate::kmi::scan::ScanJob;
use crate::kmi::{markers, signature, slot_gate};
use crate::plugin::inspect::{GateOutcome, InspectOutput, InspectSource, UnitInspection};
use crate::plugin::inspect_input::{self, DWARF};
use crate::plugin::inspect_record::IMAGE;
use crate::plugin::inspect_table::InspectTable;
use lunar_plugin_api::Failure;

/// The gate of the C/Rust signatures.
pub const SIGNATURE_GATE: &str = "signature";
/// The gate of the kCFI hashes of hooks, routes and indirect calls.
pub const HOOKS_GATE: &str = "hooks";
/// The gate of the slot records.
pub const SLOT_RECORDS_GATE: &str = "slot-records";
/// The gate of the legacy export list of the image.
pub const LEGACY_LIST_GATE: &str = "legacy-list";
/// The gate of the native export records, the export markers and the
/// object checks and kCFI readings of the glue: it never finds, it fails
/// when the plugin cannot read the objects or they are not what lunar
/// generated.
pub const EXPORT_RECORDS_GATE: &str = "export-records";
/// The inspect gates lunar judges, each with the kind of unit it judges:
/// the plugin of the runtime answers exactly these, so that no finding or
/// failure of a gate goes unjudged.
pub const GATES: [(&str, &str); 5] = [
    (SIGNATURE_GATE, "built"),
    (HOOKS_GATE, "built"),
    (SLOT_RECORDS_GATE, "built"),
    (LEGACY_LIST_GATE, "image"),
    (EXPORT_RECORDS_GATE, "built"),
];

/// Who reads the units of a build.
pub enum Inspector<'a> {
    /// The provider's plugin, for the units in the runtime's scope; lunar
    /// scans the others for the markers of its `[inspect]` (`E-VENDOR`).
    Plugin(&'a dyn InspectSource),
    /// No planned feature is in scope, so the plugin does not run: lunar
    /// scans every unit and the image for these markers (`E-PROV`).
    Markers(&'a InspectTable),
    /// No runtime is loaded: lunar checks the object format alone.
    Nobody,
}

impl<'a> Inspector<'a> {
    /// Who reads the units of the build whose scan is `scan`.
    pub fn of(scan: Option<&'a ScanJob>) -> Inspector<'a> {
        match scan {
            Some(ScanJob {
                runner: Some(runner),
                ..
            }) => Inspector::Plugin(runner.provider()),
            Some(ScanJob {
                markers: Some(table),
                ..
            }) => Inspector::Markers(table),
            _ => Inspector::Nobody,
        }
    }
}

/// One built unit of a call.
#[derive(Debug, Clone)]
pub struct Unit {
    /// The feature ID.
    pub id: String,
    /// The directory the build wrote (`out`, the module directory).
    pub base: PathBuf,
    /// The unit's object directory, relative to `base`.
    pub relative: PathBuf,
    /// The vendor of the feature, for messages.
    pub vendor: String,
    /// The feature's build description when it is in the runtime's scope;
    /// `None` outside it.
    pub inside: Option<InspectBuild>,
    /// Whether the feature provides the runtime.
    pub provider: bool,
}

impl Unit {
    /// The object directory in the build.
    pub fn dir(&self) -> PathBuf {
        self.base.join(&self.relative)
    }
}

/// The build description of the feature whose vendor source is `source`,
/// whose source facts are `facts` and to whose objects generate added
/// `members`, as the plugin gets it: every object with its sources, the
/// Rust roots by their staged names, its generated members, whether it
/// exports native exports, and the glue and parameters of a glue object,
/// as the export gate computes them.
pub fn build_of(
    source: &Path,
    facts: &crate::build::facts::FeatureFacts,
    members: &Members,
) -> Result<InspectBuild> {
    let mut spec = crate::build::manifest::read_build(source, facts)?;
    let renames = spec.stage_rust_roots();
    let exporting = export_gate::exporting_objects(source, facts, &spec, &renames)?;
    let mut params = export_gate::glue_params(source, facts, &spec, &renames)?;
    Ok(InspectBuild {
        objects: spec
            .object
            .iter()
            .map(toml::Spanned::get_ref)
            .map(|object| InspectObject {
                name: object.name.clone(),
                sources: object.all_sources().cloned().collect(),
                generated: members.get(&object.name).cloned().unwrap_or_default(),
                glue: object.glue,
                exports: exporting.contains(&object.name),
                derived_glue: object.derived_glue.clone().filter(|_| object.glue),
                params: if object.glue {
                    params.remove(&object.name).unwrap_or_default()
                } else {
                    Vec::new()
                },
            })
            .collect(),
    })
}

/// What one call found.
#[derive(Debug, Default)]
pub struct Inspection {
    /// The objects of each unit, relative to its directory.
    pub objects: BTreeMap<String, Vec<String>>,
    /// The built units handed to the plugin.
    pub handed: BTreeSet<String>,
    /// The reconciled answer; `None` when the plugin did not run.
    pub output: Option<InspectOutput>,
}

impl Inspection {
    /// The plugin's answer for the unit `id`; `None` when it was not asked.
    pub fn unit(&self, id: &str) -> Option<&UnitInspection> {
        self.output.as_ref()?.units.get(id)
    }

    /// What the plugin read of the unit `id` for the export gate; `None`
    /// when the unit was not handed to it, which then has none (a feature
    /// outside the runtime's scope, a contributor, a build without the
    /// plugin). A unit handed to it without an answer is an error.
    pub fn export_facts(&self, id: &str) -> Result<Option<ExportFacts<'_>>> {
        let Some(unit) = self.unit(id) else {
            if self.handed.contains(id) {
                return Err(anyhow!("lunar bug: no export facts of {id}")
                    .coded(ErrorDetails::default().at(id)));
            }
            return Ok(None);
        };
        let failure = match unit.gate(EXPORT_RECORDS_GATE) {
            Some(GateOutcome::Failure(failure)) => Some(failure),
            Some(GateOutcome::Findings(found)) => {
                if let Some(finding) = found.first() {
                    return Err(finding_error(id, EXPORT_RECORDS_GATE, finding));
                }
                None
            }
            None => {
                return Err(anyhow!(
                    "lunar bug: the inspect answer has no gate {EXPORT_RECORDS_GATE}"
                )
                .coded(ErrorDetails::default().at(id)));
            }
        };
        Ok(Some(ExportFacts {
            facts: &unit.facts,
            failure,
        }))
    }

    /// The objects of the unit `id`.
    pub fn objects(&self, id: &str) -> &[String] {
        self.objects.get(id).map_or(&[], Vec::as_slice)
    }
}

/// The context of the error of the object format check of `feature`, the
/// words of the hook gate that checked it before.
fn hook_gate(feature: &str) -> String {
    format!("feature {feature} kCFI hook gate")
}

/// Checks the format of the object `object` of `unit`, read as `data`.
fn format_of(unit: &Unit, object: &str, data: &[u8]) -> Result<()> {
    markers::object_format(&unit.dir().join(object).display().to_string(), data)
        .with_context(|| hook_gate(&unit.id))
        .map_err(|err| err.coded(ErrorDetails::default().at(&unit.id)))
}

/// Checks the format of the image `vmlinux` in `kernel`, read as `data`.
fn image_format(kernel: &Path, data: &[u8]) -> Result<()> {
    markers::object_format(&kernel.join("vmlinux").display().to_string(), data)
}

/// Inspects the built `units` of one call in `mode`, the image too when
/// `image` (the builtin call): lists their objects, checks their format,
/// scans those the plugin does not read for markers, copies those it
/// reads with the image in `kernel` and the DWARF text that `dwarfdump`
/// prints for a copy (called with the copy's path and a log tag), and runs
/// and reconciles the plugin. `runtime` is the Rust runtime, for messages.
pub fn run(
    inspector: &Inspector,
    mode: InspectMode,
    units: &[Unit],
    kernel: &Path,
    image: bool,
    runtime: Option<&Runtime>,
    dwarfdump: &mut dyn FnMut(&Path, &str) -> Result<String>,
) -> Result<Inspection> {
    let runtime_vendor = runtime.map_or("", |runtime| runtime.vendor.as_str());
    let krate = runtime.map(Runtime::crate_name);
    let mut inspection = Inspection::default();
    for unit in units {
        let found = inspect_input::list_objects(&unit.base, &unit.relative)?;
        inspection
            .objects
            .insert(unit.id.clone(), found.unwrap_or_default());
    }
    let plugin = match inspector {
        Inspector::Plugin(source) => Some(*source),
        _ => None,
    };
    // What lunar reads itself: every unit the plugin does not read.
    let table = match inspector {
        Inspector::Plugin(source) => Some(source.table()),
        Inspector::Markers(table) => Some(*table),
        Inspector::Nobody => None,
    };
    for unit in units
        .iter()
        .filter(|u| plugin.is_none() || u.inside.is_none())
    {
        for object in inspection.objects(&unit.id) {
            let data = inspect_input::read_object(&unit.base, &unit.relative, object)?;
            format_of(unit, object, &data)?;
            let Some(table) = table else {
                continue;
            };
            let path = unit.dir().join(object);
            let hits =
                markers::object_hits(&path.display().to_string(), &data, &table.markers.objects)?;
            if hits.is_empty() {
                continue;
            }
            return Err(match plugin {
                Some(_) => ConfigError::new(format!(
                    "{} {}: {} carries runtime records ({}), but vendor {} does not require {runtime_vendor} directly; a vendor that uses {} requires the provider's vendor directly",
                    codes::E_VENDOR,
                    unit.id,
                    path.display(),
                    hits.join(", "),
                    unit.vendor,
                    rust_runtime::crate_text(krate)
                ))
                .with_hint(format!(
                    "add {runtime_vendor} to requires of vendor {}'s vendor.toml",
                    unit.vendor
                ))
                .into(),
                None => no_provider(
                    &format!(
                        "{}: {} carries runtime records ({})",
                        unit.id,
                        path.display(),
                        hits.join(", ")
                    ),
                    krate,
                ),
            });
        }
    }
    let Some(source) = plugin else {
        if let (Inspector::Markers(table), true) = (inspector, image) {
            let data = inspect_input::read_object(kernel, Path::new(""), "vmlinux")?;
            image_format(kernel, &data)?;
            let hits = markers::image_hits(
                &data,
                &table.markers.objects.sections,
                &table.markers.image.symbols,
            )?;
            if !hits.is_empty() {
                return Err(no_provider(
                    &format!(
                        "{} carries runtime records ({})",
                        kernel.join("vmlinux").display(),
                        hits.join(", ")
                    ),
                    krate,
                ));
            }
        }
        return Ok(inspection);
    };
    let inside: Vec<&Unit> = units.iter().filter(|u| u.inside.is_some()).collect();
    if inside.is_empty() && !image {
        return Ok(inspection);
    }
    let table = source.table();
    let mut run = source.prepare()?;
    let mut asked = Vec::new();
    for (n, unit) in inside.iter().enumerate() {
        let objects = inspection.objects(&unit.id).to_vec();
        let dir = run
            .input
            .add_unit(n, &unit.base, &unit.relative, &objects)?;
        let mut dwarf = Vec::new();
        for object in &objects {
            let copy = run.input.path(&format!("{dir}/{object}"));
            let data =
                fs::read(&copy).with_context(|| format!("cannot read {}", copy.display()))?;
            format_of(unit, object, &data)?;
            if !object.ends_with(".o") {
                continue;
            }
            let selected = match markers::defined_symbols(&data, &table.dwarf.symbols) {
                Some(found) => !found.is_empty(),
                None => bail!(
                    "{}: bridge object is not readable ELF; signature checks require native unstripped objects",
                    unit.dir().join(object).display()
                ),
            };
            if !selected {
                continue;
            }
            let tag = format!("signature-{}-{}", feature::flat_name(&unit.id), dwarf.len());
            let text = dwarfdump(&copy, &tag)?;
            let relative = format!("{DWARF}/{n}/{object}.txt");
            run.input.add_text(&relative, text.as_bytes())?;
            dwarf.push(DwarfText {
                object: object.clone(),
                text: relative,
            });
        }
        inspection.handed.insert(unit.id.clone());
        asked.push(InspectUnit {
            id: unit.id.clone(),
            kind: UnitKind::Built,
            dir,
            objects,
            build: unit.inside.clone(),
            provider: unit.provider,
            dwarf,
        });
    }
    if image {
        asked.push(InspectUnit {
            id: IMAGE.to_string(),
            kind: UnitKind::Image,
            ..InspectUnit::default()
        });
    }
    // Every unit reads the image: the C callers of a built unit are in it.
    let vmlinux = run.input.add_kernel(kernel, "vmlinux")?;
    let copy = run.input.path(&vmlinux);
    let data = fs::read(&copy).with_context(|| format!("cannot read {}", copy.display()))?;
    image_format(kernel, &data)?;
    drop(data);
    let context = InspectContext {
        schema_version: INSPECT_SCHEMA_VERSION,
        mode,
        gates: source
            .inspect_gates()
            .iter()
            .map(|g| g.id.clone())
            .collect(),
        vmlinux,
        units: asked,
        ..InspectContext::default()
    };
    inspection.output = Some(crate::plugin::inspect::inspect(source, context, run)?);
    Ok(inspection)
}

/// Refuses a planned contributor outside the runtime's scope whose host
/// is in it (`E-VENDOR`): its objects are built into its host's unit,
/// which the provider's plugin reads, so its vendor would use the
/// runtime's ABI without requiring the provider directly, and the
/// plugin would read objects of a vendor outside the scope. Each of
/// `contributors` is a planned feature with its host; `units` splits the
/// planned features by the runtime's scope.
pub fn contributors_in_scope<'a>(
    contributors: impl IntoIterator<Item = (&'a str, &'a str)>,
    units: &crate::kmi::scan::Units,
) -> Result<()> {
    let Some(runtime) = &units.runtime else {
        return Ok(());
    };
    for (id, host) in contributors {
        let Some(vendor) = units.outside.get(id) else {
            continue;
        };
        if !units.inside.contains_key(host) {
            continue;
        }
        return Err(ConfigError::new(format!(
            "{} {id}: contributes objects to {host}, which is in the Rust runtime's scope, so the provider's plugin reads them, but vendor {vendor} does not require {} directly; a vendor that uses the {} crate requires the provider's vendor directly",
            codes::E_VENDOR,
            runtime.vendor,
            runtime.crate_name()
        ))
        .with_hint(format!(
            "add {} to requires of vendor {vendor}'s vendor.toml",
            runtime.vendor
        ))
        .into());
    }
    Ok(())
}

/// The `E-PROV` of runtime records in a build in which no planned feature
/// is in the runtime's scope: `what` carries them. `krate` is the
/// runtime's first crate.
fn no_provider(what: &str, krate: Option<&str>) -> anyhow::Error {
    ConfigError::new(format!(
        "{} {what}, but no planned feature is in the Rust runtime's scope, so its plugin does not read them",
        codes::E_PROV
    ))
    .with_hint(format!(
        "plan the feature that provides rust_runtime, or build the objects without {}",
        rust_runtime::crate_text(krate)
    ))
    .into()
}

/// The error of a gate that failed with `failure`: its chain, outermost
/// first, as lunar's own gates gave it.
pub fn chain_error(failure: &Failure) -> anyhow::Error {
    chain(&failure.chain)
}

fn chain(links: &[String]) -> anyhow::Error {
    let mut links = links.iter().rev();
    let mut err = anyhow!(
        "{}",
        links
            .next()
            .map_or("the gate failed without saying why", String::as_str)
    );
    for link in links {
        err = err.context(link.clone());
    }
    err
}

/// The value of the fact `fact` of kind `kind`, which reconciliation
/// made sure is there.
pub(crate) fn fact<'a, T>(fact: &'a Option<Fact<T>>, kind: &str) -> Result<&'a T> {
    match fact {
        Some(Fact::Complete { value }) => Ok(value),
        Some(Fact::Unreadable { chain: links }) => Err(chain(links)),
        None => bail!("lunar bug: the inspect answer has no {kind} fact"),
    }
}

/// The findings of `gate` of `unit`; the error of its failure.
fn findings<'a>(unit: &'a UnitInspection, gate: &str) -> Result<&'a [InspectFinding]> {
    match unit.gate(gate) {
        Some(GateOutcome::Failure(failure)) => Err(chain_error(failure)),
        Some(GateOutcome::Findings(found)) => Ok(found),
        None => bail!("lunar bug: the inspect answer has no gate {gate}"),
    }
}

/// The error of a finding of `gate` of the unit `at` that has no envelope
/// of its own: its code, object and message.
fn finding_error(at: &str, gate: &str, finding: &InspectFinding) -> anyhow::Error {
    let object = finding
        .object
        .as_deref()
        .map_or(String::new(), |object| format!("{object}: "));
    anyhow!("{} {at}: {object}{}", finding.code, finding.message)
        .context(format!("{at}: inspect gate {gate} failed"))
        .coded(ErrorDetails::default().at(at))
}

/// Fails on the first finding or failure of a gate of `unit` (of the unit
/// `at`) that lunar did not judge by name: the plugin's lock row lists no
/// other gate, but a gate added later must not pass unjudged.
pub fn unjudged(unit: &UnitInspection, at: &str) -> Result<()> {
    for (gate, outcome) in &unit.gates {
        if GATES.iter().any(|(known, _)| known == gate) {
            continue;
        }
        match outcome {
            GateOutcome::Failure(failure) => {
                return Err(chain_error(failure).coded(ErrorDetails::default().at(at)));
            }
            GateOutcome::Findings(found) => {
                if let Some(finding) = found.first() {
                    return Err(finding_error(at, gate, finding));
                }
            }
        }
    }
    Ok(())
}

/// The envelope of a C/Rust signature mismatch of `feature`.
fn signature_mismatch(feature: &str, message: &str) -> anyhow::Error {
    anyhow!("{message}")
        .context(format!("feature {feature} C/Rust signature check failed"))
        .coded(
            ErrorDetails::new("kmi.signature_mismatch")
                .hint("match the Rust declaration to the C prototype and check the vendor's allow/kmi.toml for a by-value-aggregate pin if a direct call passes a struct by value")
                .next(format!("lunar explain {feature}"))
                .at(feature),
        )
}

/// The C/Rust signature gate of the unit `feature`: the plugin's finding,
/// then each by-value aggregate it reports, which passes only in a direct
/// call of two structs of the same name and size whose size lunar
/// approves (built in, or the feature's `by-value-aggregate` entries
/// `approved`). Returns the number of objects whose DWARF text the gate
/// read, which reconciliation made sure is every one lunar handed it.
pub fn signature(
    unit: &UnitInspection,
    feature: &str,
    approved: &signature::Aggregates,
) -> Result<u64> {
    if let Some(finding) = findings(unit, SIGNATURE_GATE)?.first() {
        return Err(signature_mismatch(feature, &finding.message));
    }
    let short = |name: &str| name.rsplit("::").next().unwrap_or(name).to_string();
    let uses = fact(&unit.facts.by_value_uses, "by_value_uses")?;
    for used in &uses.uses {
        let (c, rust) = (&used.c, &used.rust);
        let size = c.bytes.filter(|bytes| Some(*bytes) == rust.bytes);
        let name = short(&c.name);
        let approved_size = signature::builtin_aggregate(&name).or(approved.get(&name).copied());
        let passes = used.call == CallKind::Direct
            && c.kind == ValueKind::Struct
            && rust.kind == ValueKind::Struct
            && !c.name.is_empty()
            && name == short(&rust.name)
            && size.is_some()
            && approved_size == size;
        if !passes {
            return Err(signature_mismatch(
                feature,
                &format!(
                    "{}: unsupported by-value aggregate: C {}, Rust {}",
                    used.at, used.c_text, used.rust_text
                ),
            ));
        }
    }
    for note in unit.notes_of(SIGNATURE_GATE) {
        progress::note(&format!("{feature}: signature: {}", note.text));
    }
    let objects = uses.objects.len();
    if objects > 0 {
        progress::detail(&format!(
            "{feature}: C/Rust signatures checked in {objects} objects"
        ));
    }
    Ok(objects as u64)
}

/// Requires objects of the unit `feature` in `dir` when `required` (a
/// builtin feature with a Rust object or a subdir, every module).
pub fn require_objects(
    feature: &str,
    objects: &[String],
    dir: &Path,
    required: bool,
) -> Result<()> {
    if required && objects.is_empty() {
        bail!(
            "{feature}: no objects found for Rust kCFI hook gate in {}",
            dir.display()
        );
    }
    Ok(())
}

/// The kCFI hook gate of the unit `feature` in `dir`: its notes, then its
/// finding or failure. Returns the number of probe definitions checked.
pub fn hooks(unit: &UnitInspection, feature: &str, dir: &Path) -> Result<u64> {
    for note in unit.notes_of(HOOKS_GATE) {
        match &note.object {
            Some(object) => {
                progress::detail(&format!("{}: {}", dir.join(object).display(), note.text));
            }
            None => progress::detail(&note.text),
        }
    }
    let found =
        findings(unit, HOOKS_GATE).map_err(|err| err.coded(ErrorDetails::default().at(feature)))?;
    if let Some(finding) = found.first() {
        return Err(anyhow!("{}", finding.message).coded(
            ErrorDetails::new("kmi.kcfi_mismatch")
                .hint("match the Rust function's type to the C function pointer type used to store or call it")
                .next(format!("lunar explain {feature}"))
                .at(feature),
        ));
    }
    let probes = fact(&unit.facts.kcfi, "kcfi")
        .map_err(|err| err.coded(ErrorDetails::default().at(feature)))?
        .probes
        .len() as u64;
    progress::detail(&format!(
        "{feature}: kCFI hook gate passed ({probes} probe definitions)"
    ));
    Ok(probes)
}

/// The slot gate (`E-SLOT-UNDECLARED`) of the unit `feature`, whose
/// `[kmi] slots` are `declared`, with the Rust runtime `runtime`. Returns
/// the number of slots.
pub fn slots(
    unit: &UnitInspection,
    feature: &str,
    declared: &[String],
    runtime: Option<&Runtime>,
) -> Result<u64> {
    if let Some(finding) = findings(unit, SLOT_RECORDS_GATE)?.first() {
        return Err(finding_error(feature, SLOT_RECORDS_GATE, finding));
    }
    let records = fact(&unit.facts.slot_records, "slot_records")?;
    let krate = runtime.map(Runtime::crate_name);
    let slots = slot_gate::check(records, feature, declared, krate)?;
    progress::detail(&format!("{feature}: slot gate passed ({slots} slots)"));
    Ok(slots as u64)
}

/// The legacy export list of the image as the plugin read it; `None` when
/// the image has none, or when the plugin did not read it (no unit `image`).
pub fn legacy(image: Option<&UnitInspection>) -> Result<Option<Vec<Entry>>> {
    let Some(image) = image else {
        return Ok(None);
    };
    if let Some(finding) = findings(image, LEGACY_LIST_GATE)?.first() {
        return Err(finding_error("vmlinux", LEGACY_LIST_GATE, finding));
    }
    unjudged(image, "vmlinux")?;
    Ok(match fact(&image.facts.legacy, "legacy")? {
        LegacyList::Absent => None,
        LegacyList::Present { entries } => Some(
            entries
                .iter()
                .map(|e| Entry {
                    symbol: e.symbol.clone(),
                    module: e.module.clone(),
                })
                .collect(),
        ),
    })
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
mod tests;
