// SPDX-License-Identifier: Apache-2.0
//! The preflight of `lunar build`: the checks that need only the project,
//! the vendor sources, `lunar.lock` and the device's stock module set, run
//! before the build fetches a toolchain or a kernel source. `lunar build
//! --plan` runs the same checks, so a plan fails where the build would.
//!
//! The checks of the feature selection that the resolution already runs
//! (relations, `[kmi]` slots claimed twice, the modules the build expects
//! not to load) fail the
//! resolution itself; the preflight adds the checks across features, against
//! the stock module set and against the tool pin:
//!
//! - `E-PATCH-OVERLAP`: two features patch the same kernel file and neither
//!   is ordered after the other.
//! - `E-SLOT-STOCK`: a selected feature claims a `[kmi]` slot that a device
//!   layer names in `vendor_slots` for a stock module that loads.
//! - `E-REPLACE-STOCK`: a feature replaces a module that the stock module
//!   set does not have.
//! - `E-MODULE-NAME`: a feature builds a module with the name of a stock
//!   module that loads, without replacing it.
//! - `E-FLAVOR`: the source and the stock module set, or with module
//!   groups that lunar builds any module set of the device, belong to
//!   different release lines (gki, ogki).
//! - `N-TOOL-PIN` / `W-TOOL-PIN`: `lunar.lock` pins no lunar, or pins
//!   another one and `--allow-tool-mismatch` let the build go ahead.
//!
//! The stock checks run when the module set comes from a locked, fetched
//! device data repository and the installed copy matches it (`checked`),
//! or when it is installed but in no data repository (`local`). Otherwise
//! (no device, no stock file, the data repository not locked or fetched,
//! the module set missing or different) they do not run, and `unchecked`
//! and `stock` say why (docs/en/spec/devices.md); without complete load
//! lists, the checks of the modules that load (`E-SLOT-STOCK`,
//! `E-MODULE-NAME`) do not run and the status is `partial`. `E-FLAVOR`
//! takes the release line from the locked data repository's `meta.toml`
//! whenever one provides the module set, installed or not. Which stock modules load follows the load
//! model of `lunar verify static` ([`crate::device::load`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::build::feature::{self, MANIFEST_FILE, PlannedFeature};
use crate::build::index::VendorIndex;
use crate::build::levels;
use crate::build::not_loaded;
use crate::build::plan;
use crate::build::problem::{self, Class, Level};
use crate::build::show::{self, Inspect};
use crate::build::vendor::VendorInput;
use crate::config::device::{ResolvedDevice, ResolvedRelations, ResolvedSlots};
use crate::config::lock::{LOCK_FILE, Lock};
use crate::config::{FeatureMode, Project};
use crate::device::boot::StockSnapshot;
use crate::device::data::{self, StockStatus};
use crate::device::load::{self, Model};
use crate::device::modules::{self, ModuleLists};
use crate::device::moduleset::{self, ModuleSetMeta};
use crate::device::verify::PARTITIONS;
use crate::infra::error::{ConfigError, location};
use crate::infra::home::Home;
use crate::tool;

/// Stable codes of the preflight findings.
pub mod codes {
    pub const E_PATCH_OVERLAP: &str = "E-PATCH-OVERLAP";
    pub const E_SLOT_STOCK: &str = "E-SLOT-STOCK";
    pub const E_REPLACE_STOCK: &str = "E-REPLACE-STOCK";
    pub const E_MODULE_NAME: &str = "E-MODULE-NAME";
    pub const E_FLAVOR: &str = "E-FLAVOR";
    pub const W_TOOL_PIN: &str = "W-TOOL-PIN";
    pub use crate::build::problem::codes::{N_TOOL_PIN, N_UNCHECKED};
}

/// One problem the preflight found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub code: &'static str,
    /// The level after the adjustments; a finding that `--allow` hides is a
    /// note here, and the reports leave it out ([`levels::hidden`]).
    pub level: Level,
    /// The class of `code`.
    pub class: Class,
    /// A lint lowered to a warning by `--warn`, `LUNAR_WARN` or `[lints]`.
    pub downgraded: bool,
    pub message: String,
    /// The file (and key or feature) to change.
    pub at: String,
    /// The rule that the input breaks.
    pub why: String,
    pub hint: String,
}

impl Finding {
    /// A finding with code `code`, at the level its class and the
    /// adjustments give it.
    pub fn new(code: &'static str, message: String, at: String, why: String, hint: String) -> Self {
        let verdict = levels::verdict(code);
        Self {
            code,
            level: verdict.level.unwrap_or(Level::Note),
            class: verdict.class,
            downgraded: verdict.downgraded.is_some(),
            message,
            at,
            why,
            hint,
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {}: {}",
            self.code, self.level, self.at, self.message
        )
    }
}

/// The result of the preflight.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Preflight {
    /// Errors first, then warnings and notes, each in check order.
    pub findings: Vec<Finding>,
    /// The checks that did not run, and why.
    pub unchecked: Vec<String>,
    /// Whether the stock module checks ran, against which module set and
    /// where it comes from (`stock` in build.json).
    pub stock: StockStatus,
    /// The findings the adjustments hid (code → count), which the plan and
    /// the build count with their own in their `suppressed`.
    #[serde(skip)]
    pub suppressed: BTreeMap<String, usize>,
}

impl Preflight {
    /// Moves the findings and the unchecked notes that the adjustments hide
    /// into `suppressed`.
    fn hide_suppressed(&mut self) {
        let suppressed = &mut self.suppressed;
        self.findings.retain(|f| {
            let hidden = levels::hidden(f.code);
            if hidden {
                *suppressed.entry(f.code.to_string()).or_default() += 1;
            }
            !hidden
        });
        if levels::hidden(codes::N_UNCHECKED) && !self.unchecked.is_empty() {
            *suppressed
                .entry(codes::N_UNCHECKED.to_string())
                .or_default() += self.unchecked.len();
            self.unchecked.clear();
        }
        // `[lints]` can make a check that did not run an error: each is then
        // an error finding, which fails the plan and the build.
        if unchecked_level() == Level::Error {
            let errors = self.unchecked.iter().map(|reason| {
                Finding::new(
                    codes::N_UNCHECKED,
                    reason.clone(),
                    "preflight".to_string(),
                    "[lints] makes N-UNCHECKED an error: every preflight check must run"
                        .to_string(),
                    "give the profile a device whose stock module set is installed \
                     (`lunar devices fetch`), or leave N-UNCHECKED a note in [lints]"
                        .to_string(),
                )
            });
            self.findings.extend(errors);
        }
    }

    /// The `N-UNCHECKED` lines of the checks that did not run, at the level
    /// the adjustments give the code; none when that level is error (they
    /// are error findings then).
    fn unchecked_lines(&self) -> Vec<String> {
        let level = unchecked_level();
        if level == Level::Error {
            return Vec::new();
        }
        self.unchecked
            .iter()
            .map(|reason| format!("{} {level} preflight: {reason}", codes::N_UNCHECKED))
            .collect()
    }

    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.level == Level::Error)
    }

    /// The warnings and notes, then the checks not run, as the lines a build
    /// prints and records in `build.json`.
    pub fn report_lines(&self) -> Vec<String> {
        self.findings
            .iter()
            .filter(|f| f.level != Level::Error)
            .map(ToString::to_string)
            .chain(self.unchecked_lines())
            .collect()
    }

    /// `Err` with the errors when there is one: the code, `at`, `why` and
    /// `hint` of the first, and every error in the message.
    pub fn into_result(self, profile: &str) -> Result<Self> {
        let errors: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|f| f.level == Level::Error)
            .collect();
        let Some(first) = errors.first() else {
            return Ok(self);
        };
        // The checks that did not run follow the errors: a clean result
        // after the fix may still leave them unchecked.
        let notes = self.unchecked_lines();
        let err = match errors.as_slice() {
            [one] if notes.is_empty() => ConfigError::new(one.message.clone()),
            [one] => ConfigError::many(std::iter::once(one.message.clone()).chain(notes).collect()),
            many => ConfigError::many(
                many.iter()
                    .map(|f| format!("{} {}: {}", f.code, f.at, f.message))
                    .chain(notes)
                    .collect(),
            ),
        };
        Err(err
            .with_code(first.code)
            .with_at(first.at.clone())
            .with_why(first.why.clone())
            .with_hint(first.hint.clone())
            .with_next(format!("lunar build {profile} --plan"))
            .into())
    }
}

/// The level of `N-UNCHECKED` after the adjustments: `[lints]` can raise it.
fn unchecked_level() -> Level {
    levels::verdict(codes::N_UNCHECKED)
        .level
        .unwrap_or(Level::Note)
}

/// Resolves profile `name` as `lunar build` does and runs the preflight on
/// it: `Err` for a resolution error or a preflight error.
pub fn run(project: &Project, home: &Home, name: &str, input: &VendorInput) -> Result<Preflight> {
    let mut result = None;
    let resolved = show::resolve_with(project, home, name, input, &mut |inspect| {
        result = Some(check(project, home, inspect)?);
        Ok(())
    })?;
    resolution_errors(&resolved.warnings, name)?;
    result.unwrap_or_default().into_result(name)
}

/// `Err` with the error-level lines of `warnings`, the formatted findings
/// of a resolution of profile `profile` (`profile show --resolved` lists
/// them, such as the `[boot]` checks): the code of the first, and every
/// error line in the message.
pub fn resolution_errors(warnings: &[String], profile: &str) -> Result<()> {
    let errors: Vec<String> = warnings
        .iter()
        .filter(|line| problem::diagnostic_level(line) == Level::Error)
        .cloned()
        .collect();
    let Some(first) = errors.first() else {
        return Ok(());
    };
    let code = levels::line_code(first).and_then(problem::code_info);
    let mut err =
        ConfigError::many(errors).with_next(format!("lunar profile show {profile} --resolved"));
    if let Some(info) = code {
        err = err.with_code(info.code);
    }
    Err(err.into())
}

/// Runs the preflight on a resolution of the profile (the `inspect` that
/// [`show::resolve_for_build`](crate::build::show::resolve_for_build) hands
/// over).
pub fn check(project: &Project, home: &Home, inspect: &Inspect<'_>) -> Result<Preflight> {
    let mut out = Preflight::default();
    let source_flavor = inspect.source.flavor.as_str();
    // The stock module set: its release line is checked with or without
    // selected features.
    let (status, locked) = stock_status(project, home, inspect)?;
    out.stock = status;
    let mut stock = match inspect.device {
        Some(device) if out.stock.runs() => stock_modules(home, device),
        _ => Err(out.stock.reason.clone().unwrap_or_default()),
    };
    if let (Err(reason), true) = (&stock, out.stock.runs()) {
        out.stock = StockStatus::unchecked(out.stock.set.as_deref(), reason.clone());
    }
    // A locked data repository says the release line of the module set,
    // whether or not the set is installed or matches: that line is the
    // one checked, never an installed copy's that disagrees.
    if let (Ok(stock), Some(locked)) = (&mut stock, &locked) {
        stock.flavor = locked.flavor.clone();
    }
    match &stock {
        Err(reason) => {
            out.unchecked
                .push(format!("stock module checks not done: {reason}"));
            if let Some(locked) = &locked {
                out.findings.extend(flavor(source_flavor, locked));
            }
        }
        Ok(stock) => {
            out.findings.extend(flavor(source_flavor, stock));
            if let Some(caveat) = &stock.caveat {
                out.stock = std::mem::take(&mut out.stock).partial(caveat);
                out.unchecked.push(caveat.clone());
            }
        }
    }
    // With module groups that lunar builds, every module set of the device
    // is checked whose release line the locked catalog knows; the build
    // checks the installed ones it does not know.
    if let Some(device) = inspect.device
        && !crate::build::device_groups(Some(device)).is_empty()
    {
        let lock = Lock::load(&project.root)?;
        let catalog = data::Catalog::load(home, &project.config.device_data, &lock)?;
        for name in &device.module_sets {
            if locked.as_ref().is_some_and(|l| &l.set == name) {
                continue;
            }
            if let Some((_, data)) = catalog.find(name) {
                out.findings.extend(flavor(
                    source_flavor,
                    &StockModules {
                        set: name.clone(),
                        file: crate::config::device::stock_file(
                            &device.device,
                            name.strip_prefix(&format!("{}-", device.device))
                                .unwrap_or(name),
                        ),
                        flavor: data.flavor.clone(),
                        ..StockModules::default()
                    },
                ));
            }
        }
    }
    if let (Some(resolved), Some(index)) = (inspect.resolved, inspect.index) {
        let selected = selected(index, &resolved.planned, &inspect.profile.layer_relations);
        let specs = feature::collect_patches(
            &resolved.planned,
            &resolved.view,
            inspect.source,
            &inspect.profile.patches,
            &project.root,
        )?;
        let patches: Vec<Patched> = specs
            .iter()
            .filter_map(|spec| {
                let id = spec.origin.strip_prefix("feature:")?;
                let text = std::fs::read(&spec.path).unwrap_or_default();
                Some(Patched {
                    feature: id.to_string(),
                    files: plan::patch_files(&String::from_utf8_lossy(&text)),
                })
            })
            .collect();
        out.findings.extend(patch_overlaps(&selected, &patches));
        if let (Ok(stock), Some(device)) = (&stock, inspect.device) {
            out.findings.extend(stock_checks(
                &selected,
                stock,
                &device.vendor_slots,
                &resolved.not_loaded.names,
            ));
        }
    }
    out.findings.extend(tool_pin(&project.root));
    out.hide_suppressed();
    out.findings.sort_by_key(|f| f.level);
    Ok(out)
}

/// A selected feature as the checks see it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Selected {
    pub id: String,
    /// Its definition file relative to the vendor root.
    pub file: String,
    pub mode: Option<FeatureMode>,
    /// The features it is ordered after: `requires`, `optional`, `after`
    /// and the requirements of the board layers.
    pub after: Vec<String>,
    pub slots: Vec<String>,
    pub replaces: Vec<String>,
    /// The modules it builds in module mode, normalized.
    pub builds: Vec<String>,
}

/// The key of the replaced stock modules in `manifest.toml`.
const REPLACES_KEY: &str = "stock.replaces";

fn selected(
    index: &VendorIndex,
    planned: &[PlannedFeature],
    layers: &[ResolvedRelations],
) -> Vec<Selected> {
    planned
        .iter()
        .map(|f| {
            let id = f.spec.name.clone();
            let v2 = &f.spec.v2;
            let file = index
                .features
                .get(&id)
                .map(|i| i.file(MANIFEST_FILE))
                .unwrap_or_else(|| format!("{id}/{MANIFEST_FILE}"));
            let mut after: Vec<String> = f.spec.requires.clone();
            after.extend(v2.manifest.relations.optional.iter().cloned());
            after.extend(v2.manifest.relations.after.iter().cloned());
            after.extend(
                layers
                    .iter()
                    .filter(|r| r.feature == id)
                    .flat_map(|r| r.relations.requires.iter().cloned()),
            );
            Selected {
                file,
                mode: Some(f.mode),
                after,
                slots: v2.manifest.kmi.slots.clone(),
                replaces: f.spec.replaces_modules.clone(),
                builds: match f.mode {
                    FeatureMode::Module => not_loaded::built_modules(&f.spec),
                    FeatureMode::Builtin => Vec::new(),
                },
                id,
            }
        })
        .collect()
}

/// The kernel files one feature's patches touch.
#[derive(Debug, Clone)]
pub(crate) struct Patched {
    pub feature: String,
    pub files: Vec<String>,
}

/// Whether `from` is ordered after `to`, directly or through other selected
/// features.
fn ordered_after(selected: &BTreeMap<&str, &Selected>, from: &str, to: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = vec![from];
    while let Some(id) = queue.pop() {
        let Some(feature) = selected.get(id) else {
            continue;
        };
        for next in &feature.after {
            if next == to {
                return true;
            }
            if seen.insert(next.as_str()) {
                queue.push(next);
            }
        }
    }
    false
}

/// `E-PATCH-OVERLAP`, one finding per pair of features, in apply order.
/// `selected` is in build order, which is the order the patches apply in.
pub(crate) fn patch_overlaps(selected: &[Selected], patches: &[Patched]) -> Vec<Finding> {
    let by_id: BTreeMap<&str, &Selected> = selected.iter().map(|s| (s.id.as_str(), s)).collect();
    let position: BTreeMap<&str, usize> = selected
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), i))
        .collect();
    let mut by_file: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for patch in patches {
        for file in &patch.files {
            let list = by_file.entry(file).or_default();
            if !list.contains(&patch.feature.as_str()) {
                list.push(&patch.feature);
            }
        }
    }
    // (earlier, later) -> files
    let mut pairs: BTreeMap<(usize, usize), Vec<&str>> = BTreeMap::new();
    for (file, features) in &by_file {
        for (i, a) in features.iter().enumerate() {
            for b in &features[i + 1..] {
                let (Some(&pa), Some(&pb)) = (position.get(a), position.get(b)) else {
                    continue;
                };
                let (early, late) = if pa < pb { (a, b) } else { (b, a) };
                if ordered_after(&by_id, late, early) || ordered_after(&by_id, early, late) {
                    continue;
                }
                pairs
                    .entry((pa.min(pb), pa.max(pb)))
                    .or_default()
                    .push(file);
            }
        }
    }
    pairs
        .into_iter()
        .map(|((early, late), files)| {
            let (early, late) = (&selected[early], &selected[late]);
            let key = "relations.after";
            let fix = format!("add \"{}\" to relations.after of {}", early.id, late.id);
            Finding::new(codes::E_PATCH_OVERLAP, format!(
                    "features {} and {} both patch {}, and neither is ordered after the other",
                    early.id,
                    late.id,
                    files.join(", ")
                ), location(&late.file, None, Some(key)), "the patches of unordered features apply in the order the layers list the features, which changes when a layer or the profile lists them differently; the later patch may then fail or apply to other code".to_string(), format!("{fix} (the feature whose patch applies later)"))
        })
        .collect()
}

/// Where the stock module set of the build comes from: a device data
/// repository of lunar.toml `devices` (checked when the installed copy
/// matches it), a module set installed by hand (local), or nowhere
/// (unchecked, with the reason). With it, the module set as the locked
/// data repository describes it, for `E-FLAVOR`: its modules are unknown
/// until it is installed, its release line is not.
fn stock_status(
    project: &Project,
    home: &Home,
    inspect: &Inspect<'_>,
) -> Result<(StockStatus, Option<StockModules>)> {
    let Some(device) = inspect.device else {
        return Ok((
            StockStatus::unchecked(None, "the profile names no device"),
            None,
        ));
    };
    let Some(stock) = device.stock.as_deref() else {
        return Ok((
            StockStatus::unchecked(None, "no stock file is merged"),
            None,
        ));
    };
    let set = crate::config::device::module_set_name(&device.device, stock);
    let lock = Lock::load(&project.root)?;
    let catalog = data::Catalog::load(home, &project.config.device_data, &lock)?;
    let locked = catalog.find(&set).map(|(_, data)| StockModules {
        set: set.clone(),
        file: crate::config::device::stock_file(&device.device, stock),
        flavor: data.flavor.clone(),
        ..StockModules::default()
    });
    Ok((
        data::stock_status(home, &catalog, &set, &inspect.profile.name),
        locked,
    ))
}

/// The modules of a stock module set, by normalized name.
#[derive(Debug, Clone, Default)]
pub(crate) struct StockModules {
    /// The module set.
    pub set: String,
    /// The board file of the stock layer.
    pub file: String,
    pub flavor: String,
    /// Every module of the set: name -> partitions.
    pub present: BTreeMap<String, Vec<String>>,
    /// The modules that load, before the build's modules not loaded: name ->
    /// partition. `None` when the load lists cannot be read completely.
    pub loads: Option<BTreeMap<String, String>>,
    /// Why `loads` is `None`.
    pub caveat: Option<String>,
}

fn stock_modules(home: &Home, device: &ResolvedDevice) -> Result<StockModules, String> {
    let snapshot = StockSnapshot::load(home, device);
    let (Some(name), meta) = (&snapshot.name, &snapshot.meta) else {
        return Err("no stock file is merged".to_string());
    };
    let meta = meta.as_ref().map_err(Clone::clone)?;
    let dir = moduleset::module_set_dir(home, name).map_err(|e| format!("{e:#}"))?;
    Ok(read_stock(name, &snapshot.file, &dir, meta))
}

/// The stock modules of module set `name` (in `dir`, described by `meta`),
/// whose stock layer is board file `file`.
fn read_stock(name: &str, file: &str, dir: &Path, meta: &ModuleSetMeta) -> StockModules {
    let mut stock = StockModules {
        set: name.to_string(),
        file: file.to_string(),
        flavor: meta.flavor.clone(),
        ..StockModules::default()
    };
    for (partition, part) in &meta.partitions {
        for file in part.module_sha256.keys() {
            stock
                .present
                .entry(modules::module_name(file))
                .or_default()
                .push(partition.clone());
        }
    }
    match load_lists(dir, meta) {
        Ok(lists) => {
            let model = Model::new(
                lists
                    .iter()
                    .map(|(partition, files, lists)| load::Partition {
                        name: partition,
                        files: files.clone(),
                        lists,
                    })
                    .collect(),
            );
            stock.loads = Some(
                model
                    .loads()
                    .into_iter()
                    .map(|slot| {
                        (
                            modules::module_name(model.file(slot)),
                            model.parts()[slot.0].name.to_string(),
                        )
                    })
                    .collect(),
            );
        }
        Err(reason) => {
            stock.caveat = Some(format!(
                "the stock modules that load are unknown ({reason}), so the checks of loading modules (E-SLOT-STOCK, E-MODULE-NAME) did not run; extract module set {name} again"
            ));
        }
    }
    stock
}

/// The partitions of the load model with their module files and lists, in
/// the model's order; `Err` when a partition directory is missing, or a
/// list that `meta.toml` records (by its hash, or for `modules.load` by its
/// line count) is missing, unreadable or not the recorded file.
fn load_lists<'m>(dir: &Path, meta: &'m ModuleSetMeta) -> Result<Vec<ReadPartition<'m>>, String> {
    const READ: [&str; 5] = [
        modules::LOAD_FILE,
        modules::DEP_FILE,
        modules::SOFTDEP_FILE,
        modules::BLOCKLIST_FILE,
        modules::SYSTEM_BLOCKLIST_FILE,
    ];
    let mut out = Vec::new();
    for partition in PARTITIONS {
        let Some(part) = meta.partitions.get(partition) else {
            continue;
        };
        let root = dir.join(partition);
        if !root.is_dir() {
            return Err(format!("{} is missing", root.display()));
        }
        for list in READ {
            let recorded = part.list_sha256.get(list);
            let counted = list == modules::LOAD_FILE && part.load_lines > 0;
            if recorded.is_none() && !counted {
                continue;
            }
            let path = root.join(list);
            let data = std::fs::read(&path).map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => format!("{} is missing", path.display()),
                _ => format!("cannot read {}: {err}", path.display()),
            })?;
            let complete = match recorded {
                Some(sha) => moduleset::sha256(&data) == *sha,
                None => {
                    modules::parse_load(&String::from_utf8_lossy(&data)).len() == part.load_lines
                }
            };
            if !complete {
                return Err(format!(
                    "{} is not the file meta.toml records",
                    path.display()
                ));
            }
        }
        let lists = ModuleLists::read(&root).map_err(|e| format!("{e:#}"))?;
        let files = part.module_sha256.keys().map(String::as_str).collect();
        out.push((partition, files, lists));
    }
    Ok(out)
}

/// A partition of a module set for the load model: its name, its module
/// files and its lists.
type ReadPartition<'m> = (&'static str, Vec<&'m str>, ModuleLists);

const FLAVOR_WHY: &str = "gki and ogki are separate release lines and are never mixed: a kernel of one on a phone of the other can leave its data unreadable";

/// `E-FLAVOR`: a gki source for an ogki stock module set, or the reverse.
pub(crate) fn flavor(source_flavor: &str, stock: &StockModules) -> Option<Finding> {
    (source_flavor != stock.flavor).then(|| Finding::new(codes::E_FLAVOR, format!(
            "the source is {source_flavor} and the stock module set {} is {}",
            stock.set, stock.flavor
        ), location(&stock.file, None, None), FLAVOR_WHY.to_string(), format!(
            "build this device with a {} source, or merge a stock file of the {source_flavor} line",
            stock.flavor
        )))
}

/// `E-SLOT-STOCK`, `E-REPLACE-STOCK` and `E-MODULE-NAME`; the first and
/// the last only when `stock.loads` is known.
pub(crate) fn stock_checks(
    selected: &[Selected],
    stock: &StockModules,
    vendor_slots: &[ResolvedSlots],
    not_loaded: &[String],
) -> Vec<Finding> {
    let blocked: BTreeSet<String> = not_loaded.iter().map(|m| modules::module_name(m)).collect();
    let loading = |name: &str| -> Option<&str> {
        let partition = stock.loads.as_ref()?.get(name)?;
        (!blocked.contains(name)).then_some(partition.as_str())
    };
    let mut out = Vec::new();
    for slots in vendor_slots {
        let module = modules::module_name(&slots.module);
        if loading(&module).is_none() {
            continue;
        }
        for slot in &slots.slots {
            for feature in selected.iter().filter(|f| f.slots.contains(slot)) {
                out.push(Finding::new(codes::E_SLOT_STOCK, format!(
                        "feature {} claims [kmi] slot {slot}, which stock module {} uses ({}) and which loads from module set {}",
                        feature.id, slots.module, slots.origin.file, stock.set
                    ), location(&feature.file, None, Some("kmi.slots")), "a reserved field has one user: the feature and the stock module would overwrite each other's data".to_string(), format!(
                        "claim another slot, or have a builtin feature replace {} ([stock] replaces) so that it no longer loads",
                        slots.module
                    )));
            }
        }
    }
    // Both modes: a builtin replacement does not load (a plugin keeps it out), a
    // module replacement is what the device checks (G-REPLACE) compare.
    for feature in selected {
        for module in &feature.replaces {
            if !stock.present.contains_key(&modules::module_name(module)) {
                out.push(Finding::new(codes::E_REPLACE_STOCK, format!(
                        "feature {} replaces module {module}, which module set {} does not have",
                        feature.id, stock.set
                    ), location(&feature.file, None, Some(REPLACES_KEY)), "stock.replaces names the stock modules the feature stands in for; a name the phone does not have replaces nothing, and the module it meant keeps loading next to the feature".to_string(), format!(
                        "write the module's name as module set {} has it (the modules of `lunar modules show {} --json`), or remove it",
                        stock.set, stock.set
                    )));
            }
        }
    }
    for feature in selected
        .iter()
        .filter(|f| f.mode == Some(FeatureMode::Module))
    {
        let replaced: BTreeSet<String> = feature
            .replaces
            .iter()
            .map(|m| modules::module_name(m))
            .collect();
        for module in &feature.builds {
            if replaced.contains(module) {
                continue;
            }
            let Some(partition) = loading(module) else {
                continue;
            };
            out.push(Finding::new(codes::E_MODULE_NAME, format!(
                    "feature {} builds module {module}, and module set {} has a module of that name that loads from {partition}",
                    feature.id, stock.set
                ), location(&feature.file, None, None), "two modules of one name: the kernel loads whichever comes first and refuses the other".to_string(), format!(
                    "list {module} in {REPLACES_KEY} of {} (or write `replaces = true`) if it stands in for the stock module, or rename the module",
                    feature.id
                )));
        }
    }
    out
}

/// `N-TOOL-PIN` and `W-TOOL-PIN`.
fn tool_pin(root: &Path) -> Option<Finding> {
    let lock = Lock::load(root).ok()?;
    let at = location(LOCK_FILE, None, Some("lunar"));
    match &lock.lunar {
        None => Some(Finding::new(codes::N_TOOL_PIN, "no lunar is pinned".to_string(), at, "without a pin any lunar builds the project with the defaults and templates compiled into it".to_string(), "run `lunar lock --tool` with the lunar the project is built with".to_string())),
        Some(_) => lock.tool_mismatch(&tool::running()).map(|err| Finding::new(codes::W_TOOL_PIN, format!("{} (--allow-tool-mismatch)", err.problems.join("; ")), at, "the defaults and templates compiled into this lunar may differ from the pinned one".to_string(), err.details.hint.clone().unwrap_or_default())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::device::{Layer, Origin};

    fn feature(id: &str, mode: FeatureMode) -> Selected {
        Selected {
            id: id.to_string(),
            file: format!("{id}/manifest.toml"),
            mode: Some(mode),
            ..Selected::default()
        }
    }

    fn patched(feature: &str, files: &[&str]) -> Patched {
        Patched {
            feature: feature.to_string(),
            files: files.iter().map(|f| f.to_string()).collect(),
        }
    }

    fn assert_explained(finding: &Finding) {
        assert!(!finding.at.is_empty(), "{finding:?}");
        assert!(!finding.why.is_empty(), "{finding:?}");
        assert!(!finding.hint.is_empty(), "{finding:?}");
    }

    #[test]
    fn unordered_features_patching_one_file_are_reported_once_per_pair() {
        let selected = vec![
            feature("a", FeatureMode::Builtin),
            feature("b", FeatureMode::Builtin),
        ];
        let patches = [
            patched("a", &["mm/vmscan.c", "mm/rmap.c"]),
            patched("b", &["mm/rmap.c", "mm/vmscan.c"]),
            patched("b", &["mm/vmscan.c"]),
        ];
        let found = patch_overlaps(&selected, &patches);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::E_PATCH_OVERLAP);
        assert_eq!(found[0].level, Level::Warning);
        assert_eq!(found[0].at, "b/manifest.toml: relations.after");
        assert!(found[0].message.contains("mm/rmap.c, mm/vmscan.c"));
        assert!(
            found[0]
                .hint
                .starts_with("add \"a\" to relations.after of b")
        );
        assert_explained(&found[0]);
    }

    #[test]
    fn ordered_features_may_patch_one_file() {
        for (b_after, c_after) in [(vec!["a"], vec![]), (vec![], vec!["b"])] {
            let mut a = feature("a", FeatureMode::Builtin);
            let mut b = feature("b", FeatureMode::Builtin);
            let mut c = feature("c", FeatureMode::Builtin);
            b.after = b_after.iter().map(|s| s.to_string()).collect();
            c.after = c_after.iter().map(|s| s.to_string()).collect();
            // c after b after a: transitively ordered; a third feature
            // ordered only after b still counts as ordered after a.
            if c.after.is_empty() {
                c.after = vec!["b".to_string()];
            } else {
                b.after = vec!["a".to_string()];
            }
            a.after.clear();
            let selected = vec![a, b, c];
            let patches = [
                patched("a", &["x.c"]),
                patched("b", &["x.c"]),
                patched("c", &["x.c"]),
            ];
            assert!(patch_overlaps(&selected, &patches).is_empty());
        }
    }

    fn stock() -> StockModules {
        StockModules {
            set: "dev-1.0".to_string(),
            file: "boards/device/dev/stock/1.0.toml".to_string(),
            flavor: "gki".to_string(),
            present: ["zram", "foo", "quiet"]
                .iter()
                .map(|m| (m.to_string(), vec!["vendor_dlkm".to_string()]))
                .collect(),
            loads: Some(
                ["zram", "foo"]
                    .iter()
                    .map(|m| (m.to_string(), "vendor_dlkm".to_string()))
                    .collect(),
            ),
            caveat: None,
        }
    }

    fn slots(module: &str, slot: &str) -> ResolvedSlots {
        ResolvedSlots {
            module: module.to_string(),
            slots: vec![slot.to_string()],
            origin: Origin {
                layer: Layer::Device,
                file: "boards/device/dev/device.toml".to_string(),
            },
        }
    }

    const SLOT: &str = "mem_cgroup.android_oem_data1[0]";

    #[test]
    fn a_slot_of_a_stock_module_that_loads_is_an_error() {
        let mut claimer = feature("x", FeatureMode::Module);
        claimer.slots = vec![SLOT.to_string()];
        let found = stock_checks(&[claimer.clone()], &stock(), &[slots("zram", SLOT)], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::E_SLOT_STOCK);
        assert_eq!(found[0].level, Level::Error);
        assert_eq!(found[0].at, "x/manifest.toml: kmi.slots");
        assert_explained(&found[0]);
        // Blocked by the kernel, or not loaded by the stock lists: no user.
        assert!(
            stock_checks(
                &[claimer.clone()],
                &stock(),
                &[slots("zram", SLOT)],
                &["zram".to_string()]
            )
            .is_empty()
        );
        assert!(
            stock_checks(&[claimer.clone()], &stock(), &[slots("quiet", SLOT)], &[]).is_empty()
        );
        // Unknown load lists: not checked (the caveat says so).
        let unknown = StockModules {
            loads: None,
            ..stock()
        };
        assert!(stock_checks(&[claimer], &unknown, &[slots("zram", SLOT)], &[]).is_empty());
    }

    #[test]
    fn a_replacement_of_a_missing_module_is_an_error_in_both_modes() {
        for mode in [FeatureMode::Builtin, FeatureMode::Module] {
            let mut feature = feature("r", mode);
            feature.replaces = vec!["zram".to_string(), "ghost-mod".to_string()];
            let found = stock_checks(&[feature.clone()], &stock(), &[], &[]);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].code, codes::E_REPLACE_STOCK);
            assert_eq!(found[0].level, Level::Error);
            assert_eq!(found[0].at, "r/manifest.toml: stock.replaces");
            assert!(found[0].message.contains("ghost-mod"));
            assert!(found[0].hint.contains("lunar modules show dev-1.0 --json"));
            assert_explained(&found[0]);
            // Still checked when the load lists are unknown.
            let unknown = StockModules {
                loads: None,
                ..stock()
            };
            assert_eq!(stock_checks(&[feature], &unknown, &[], &[]).len(), 1);
        }
    }

    #[test]
    fn a_module_named_like_a_stock_module_that_loads_is_an_error() {
        let mut module = feature("m", FeatureMode::Module);
        module.builds = vec!["foo".to_string(), "quiet".to_string(), "new".to_string()];
        let found = stock_checks(&[module.clone()], &stock(), &[], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::E_MODULE_NAME);
        assert_eq!(found[0].level, Level::Error);
        assert!(found[0].message.contains("module foo"));
        assert_explained(&found[0]);
        module.replaces = vec!["foo".to_string()];
        assert!(stock_checks(&[module], &stock(), &[], &[]).is_empty());
    }

    #[test]
    fn mixing_release_lines_is_an_error() {
        assert!(flavor("gki", &stock()).is_none());
        let found = flavor("ogki", &stock()).expect("a finding");
        assert_eq!(found.code, codes::E_FLAVOR);
        assert_eq!(found.level, Level::Error);
        assert_eq!(found.at, "boards/device/dev/stock/1.0.toml");
        assert_explained(&found);
    }

    /// A partition of a test module set: its name, its module files and
    /// its list files with their contents.
    type FixturePartition<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)]);

    fn module_set(name: &str, partitions: &[FixturePartition<'_>]) -> (PathBuf, ModuleSetMeta) {
        let dir =
            std::env::temp_dir().join(format!("lunar-preflight-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut text = format!(
            "name = \"{name}\"\nflavor = \"gki\"\nkmi = \"android16-6.12:6\"\nextracted_at = \"x\"\ntool_version = \"0\"\nsources = []\n"
        );
        for (partition, files, lists) in partitions {
            std::fs::create_dir_all(dir.join(partition)).unwrap();
            let load_lines = lists
                .iter()
                .find(|(list, _)| *list == modules::LOAD_FILE)
                .map_or(0, |(_, t)| modules::parse_load(t).len());
            text.push_str(&format!(
                "\n[partitions.{partition}]\nmodules = {}\nload_lines = {load_lines}\n[partitions.{partition}.module_sha256]\n",
                files.len()
            ));
            for file in *files {
                text.push_str(&format!("\"{file}\" = \"0\"\n"));
            }
            text.push_str(&format!("[partitions.{partition}.list_sha256]\n"));
            for (list, content) in *lists {
                std::fs::write(dir.join(partition).join(list), content).unwrap();
                text.push_str(&format!(
                    "\"{list}\" = \"{}\"\n",
                    moduleset::sha256(content.as_bytes())
                ));
            }
        }
        (dir, toml::from_str(&text).unwrap())
    }

    fn loading(stock: &StockModules) -> Vec<(&str, &str)> {
        stock
            .loads
            .as_ref()
            .expect("known load lists")
            .iter()
            .map(|(name, partition)| (name.as_str(), partition.as_str()))
            .collect()
    }

    #[test]
    fn stock_modules_load_as_lunar_verify_static_loads_them() {
        // system_dlkm by dependency: zram loads because a vendor module
        // depends on it, lonely does not; the vendor blocklist filters the
        // vendor list only.
        let (dir, meta) = module_set(
            "deps",
            &[
                (
                    "vendor_boot",
                    &["early.ko"],
                    &[("modules.load", "early.ko\n")],
                ),
                (
                    "vendor_dlkm",
                    &["consumer.ko", "skipped.ko"],
                    &[
                        ("modules.load", "consumer.ko\nskipped.ko\n"),
                        (
                            "modules.dep",
                            "/vendor/lib/modules/consumer.ko: /system/lib/modules/zram.ko\n",
                        ),
                        ("modules.blocklist", "blocklist skipped\n"),
                    ],
                ),
                (
                    "system_dlkm",
                    &["lonely.ko", "zram.ko"],
                    &[("modules.load", "kernel/zram.ko\nkernel/lonely.ko\n")],
                ),
            ],
        );
        let stock = read_stock("deps", "s.toml", &dir, &meta);
        assert_eq!(stock.caveat, None);
        assert_eq!(
            loading(&stock),
            [
                ("consumer", "vendor_dlkm"),
                ("early", "vendor_boot"),
                ("zram", "system_dlkm")
            ]
        );
        assert_eq!(stock.present.len(), 5);
        // A slot of zram is taken: the check sees it loading.
        let mut claimer = feature("x", FeatureMode::Builtin);
        claimer.slots = vec![SLOT.to_string()];
        let found = stock_checks(&[claimer], &stock, &[slots("zram", SLOT)], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn incomplete_module_sets_leave_the_loading_modules_unknown() {
        let lists: &[(&str, &str)] = &[("modules.load", "zram.ko\n")];
        let (dir, meta) = module_set("partial", &[("vendor_dlkm", &["zram.ko"], lists)]);
        assert!(read_stock("partial", "s.toml", &dir, &meta).loads.is_some());
        // A list that is not the recorded file (cut short).
        std::fs::write(dir.join("vendor_dlkm/modules.load"), "").unwrap();
        let caveat = read_stock("partial", "s.toml", &dir, &meta)
            .caveat
            .expect("a caveat");
        assert!(
            caveat.contains("is not the file meta.toml records"),
            "{caveat}"
        );
        // Without a hash the line count of modules.load is compared.
        let mut counted = meta.clone();
        counted
            .partitions
            .get_mut("vendor_dlkm")
            .unwrap()
            .list_sha256
            .clear();
        assert!(
            read_stock("partial", "s.toml", &dir, &counted)
                .loads
                .is_none()
        );
        std::fs::write(dir.join("vendor_dlkm/modules.load"), "zram.ko\n").unwrap();
        assert!(
            read_stock("partial", "s.toml", &dir, &counted)
                .loads
                .is_some()
        );
        // A list that meta.toml records is missing.
        std::fs::remove_file(dir.join("vendor_dlkm/modules.load")).unwrap();
        let stock = read_stock("partial", "s.toml", &dir, &meta);
        assert!(stock.loads.is_none());
        let caveat = stock.caveat.expect("a caveat");
        assert!(caveat.contains("modules.load is missing"), "{caveat}");
        // Only meta.toml: the partition directory is missing.
        std::fs::remove_dir_all(dir.join("vendor_dlkm")).unwrap();
        let stock = read_stock("partial", "s.toml", &dir, &meta);
        assert!(stock.loads.is_none());
        assert!(stock.present.contains_key("zram"));
        let mut claimer = feature("x", FeatureMode::Builtin);
        claimer.slots = vec![SLOT.to_string()];
        assert!(stock_checks(&[claimer], &stock, &[slots("zram", SLOT)], &[]).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hidden_findings_and_unchecked_notes_are_counted_out() {
        let levels = levels::Levels::new(false)
            .with_cli(&[], &["notes".to_string()])
            .unwrap();
        levels::scoped(levels, || {
            let finding = |code| {
                Finding::new(
                    code,
                    "m".to_string(),
                    "a.toml".to_string(),
                    "w".to_string(),
                    "h".to_string(),
                )
            };
            let mut preflight = Preflight {
                findings: vec![finding(codes::N_TOOL_PIN), finding(codes::W_TOOL_PIN)],
                unchecked: vec!["one".to_string(), "two".to_string()],
                stock: StockStatus::default(),
                suppressed: BTreeMap::new(),
            };
            preflight.hide_suppressed();
            assert_eq!(preflight.findings.len(), 1);
            assert_eq!(preflight.findings[0].code, codes::W_TOOL_PIN);
            assert!(preflight.unchecked.is_empty());
            assert_eq!(
                preflight.suppressed,
                BTreeMap::from([
                    (codes::N_TOOL_PIN.to_string(), 1),
                    (codes::N_UNCHECKED.to_string(), 2)
                ])
            );
            assert_eq!(preflight.report_lines(), ["W-TOOL-PIN warning a.toml: m"]);
        });
    }

    #[test]
    fn lints_raise_the_checks_that_did_not_run() {
        let preflight = || Preflight {
            unchecked: vec!["stock module checks not done: no device".to_string()],
            stock: StockStatus::unchecked(None, "no device"),
            ..Preflight::default()
        };
        let raised = |setting| {
            levels::Levels::new(false)
                .with_project(&BTreeMap::from([(codes::N_UNCHECKED.to_string(), setting)]))
                .unwrap()
        };
        levels::scoped(raised(levels::Setting::Warn), || {
            let mut warned = preflight();
            warned.hide_suppressed();
            assert!(!warned.has_errors());
            assert_eq!(
                warned.report_lines(),
                ["N-UNCHECKED warning preflight: stock module checks not done: no device"]
            );
        });
        levels::scoped(raised(levels::Setting::Deny), || {
            let mut denied = preflight();
            denied.hide_suppressed();
            assert!(denied.has_errors());
            assert!(denied.report_lines().is_empty());
            let err = denied.into_result("p").unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains("stock module checks not done: no device"),
                "{message}"
            );
            assert_eq!(
                crate::infra::error::explicit_code(&err),
                Some(codes::N_UNCHECKED)
            );
        });
    }

    #[test]
    fn errors_fail_with_the_first_error_explained() {
        let warning = Finding::new(
            codes::W_TOOL_PIN,
            "w".to_string(),
            "w.toml".to_string(),
            "w".to_string(),
            "w".to_string(),
        );
        let only_warnings = Preflight {
            findings: vec![warning.clone()],
            unchecked: vec!["stock module checks not done: no device".to_string()],
            stock: StockStatus::unchecked(None, "no device"),
            suppressed: BTreeMap::new(),
        };
        let noted = Preflight {
            findings: vec![Finding::new(
                codes::E_MODULE_NAME,
                "e".to_string(),
                "e.toml".to_string(),
                "e".to_string(),
                "e".to_string(),
            )],
            ..only_warnings.clone()
        };
        let message = format!("{:#}", noted.into_result("p").unwrap_err());
        assert!(
            message.contains("N-UNCHECKED note preflight: stock module checks not done: no device"),
            "{message}"
        );
        let ok = only_warnings.into_result("p").expect("warnings pass");
        assert_eq!(
            ok.report_lines(),
            [
                "W-TOOL-PIN warning w.toml: w",
                "N-UNCHECKED note preflight: stock module checks not done: no device"
            ]
        );
        let error = |code, at: &str| {
            Finding::new(
                code,
                format!("{code} message"),
                at.to_string(),
                format!("{code} why"),
                format!("{code} hint"),
            )
        };
        for errors in [1, 2] {
            let mut findings = vec![error(codes::E_FLAVOR, "a.toml")];
            if errors == 2 {
                findings.push(error(codes::E_SLOT_STOCK, "b.toml: kmi.slots"));
            }
            findings.push(warning.clone());
            let err = Preflight {
                findings,
                unchecked: Vec::new(),
                stock: StockStatus::default(),
                suppressed: BTreeMap::new(),
            }
            .into_result("p")
            .unwrap_err();
            let report = crate::infra::error::error_report(&err);
            assert_eq!(report.code, codes::E_FLAVOR);
            assert_eq!(report.at.as_deref(), Some("a.toml"));
            assert_eq!(report.why.as_deref(), Some("E-FLAVOR why"));
            assert_eq!(report.hint.as_deref(), Some("E-FLAVOR hint"));
            assert_eq!(report.next, ["lunar build p --plan"]);
            assert_eq!(report.exit_code, crate::infra::report::EXIT_CONFIG);
            let message = format!("{err:#}");
            if errors == 1 {
                assert_eq!(message, "E-FLAVOR message");
            } else {
                assert!(message.contains("E-SLOT-STOCK b.toml: kmi.slots: E-SLOT-STOCK message"));
                assert!(!message.contains("w.toml"));
            }
        }
    }

    #[test]
    fn the_tool_pin_is_a_note_when_missing_and_a_warning_when_it_differs() {
        let root = std::env::temp_dir().join(format!("lunar-preflight-pin-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join(LOCK_FILE);

        std::fs::write(&lock, "version = 4\n").unwrap();
        let missing = tool_pin(&root).expect("no pin is a note");
        assert_eq!(
            (missing.code, missing.level),
            (codes::N_TOOL_PIN, Level::Note)
        );
        assert_eq!(missing.at, "lunar.lock: lunar");

        std::fs::write(
            &lock,
            "version = 4\n\n[lunar]\nversion = \"0.0.0\"\ncommit = \"0000000000000000000000000000000000000000\"\n",
        )
        .unwrap();
        let other = tool_pin(&root).expect("another pin is a warning");
        assert_eq!(
            (other.code, other.level),
            (codes::W_TOOL_PIN, Level::Warning)
        );
        assert!(
            other
                .message
                .contains("0000000000000000000000000000000000000000"),
            "{}",
            other.message
        );
        assert!(!other.why.is_empty() && !other.hint.is_empty());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
