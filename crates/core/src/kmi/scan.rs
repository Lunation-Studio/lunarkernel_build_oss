// SPDX-License-Identifier: Apache-2.0
//! The judgments of the source checks of the features that use the lunar
//! crates, from what the Rust runtime's plugin reports (the `scan` stage,
//! [`crate::plugin::scan`]).
//!
//! The plugin reads copies of the sources and reports facts (unsafe
//! sites, the paths sources name, the first macro style violation of each
//! source) and findings (the source rules, `W-CORE-FFI`, `W-RUST-ORDER`,
//! `W-LUNAR-PREFIX`). lunar lists the feature directories, decides what it
//! cannot read and says so in its own words, and keeps every judgment that
//! takes an exemption entry or a budget: the counts against the `unsafe`
//! and `raw-outside-ffi` budgets (`E-BUDGET`, `W-BUDGET-SLACK`), the FFI
//! boundaries, the kernel paths of features and of the runtime's public
//! interface (`E-RUST`), and the notes of a build.
//!
//! The units are the features in the runtime's scope: those of the
//! provider's vendor and of the vendors that require it directly
//! ([`crate::plugin::hook::Scope::of_vendor`]), in whichever repository
//! with features they lie. A feature outside it is not handed to the
//! plugin: its unsafe and kernel path checks are judged on empty facts,
//! and a Rust source in it is an `E-VENDOR` (`E-PROV` when no feature
//! provides the runtime). The runtime itself comes from lunar's
//! repository: one provided by another repository is
//! `vendor.not_supported`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use lunar_plugin_api::scan::{Fact, FailureKind, Finding, ScanBoundaries, ScanView, Site};

use super::kernel_imports::covers;
use super::unsafe_source::{BLESS_HINT, boundaries, sources};
use crate::allow::{
    self, Entry, LUNAR_KERNEL_API, MACRO_STYLE, ProviderScope, RAW_OUTSIDE_FFI, UNSAFE,
};
use crate::build::index::VendorIndex;
use crate::build::manifest::objects::FFI_NAME;
use crate::build::problem::{Problem, code_info, codes};
use crate::build::provenance::Scratch;
use crate::build::rust_runtime::{self, Runtime};
use crate::config::Project;
use crate::infra::error::ConfigError;
use crate::infra::home::Home;
use crate::plugin::hook::Scope;
use crate::plugin::inspect_record::{InspectCounts, InspectRecord, Inspected};
use crate::plugin::inspect_table::InspectTable;
use crate::plugin::scan::{
    FactSource, GateOutcome, RequestUnit, ScanOrigin, ScanOutput, ScanRequest, ScanRunner,
    ScanSetup, UnitAnswer,
};
use crate::plugin::scan_input::UnitInput;
use crate::plugin::scan_record::ScanRecord;
use crate::source::version::Date;

/// The gate of the lunar macro style.
pub const MACRO_STYLE_GATE: &str = "macro-style";
/// The gate of the unsafe budgets and the source rules.
pub const UNSAFE_GATE: &str = "unsafe";
/// The gate of the paths sources name.
pub const KERNEL_IMPORTS_GATE: &str = "kernel-imports";
/// The gate of the order of items.
pub const RUST_ORDER_GATE: &str = "rust-order";
/// The gate of names with a redundant `lunar_` prefix.
pub const LUNAR_PREFIX_GATE: &str = "lunar-prefix";
/// The gates lunar judges, in the order their problems are reported for
/// each feature; the plugin's other scan gates follow in its order.
pub const SCAN_GATES: [&str; 5] = [
    MACRO_STYLE_GATE,
    UNSAFE_GATE,
    KERNEL_IMPORTS_GATE,
    RUST_ORDER_GATE,
    LUNAR_PREFIX_GATE,
];

/// What scanning one feature against its unsafe budget found.
#[derive(Debug, Default)]
pub struct Scan {
    /// The count of every scanned file, relative to the feature directory.
    pub counts: BTreeMap<String, usize>,
    /// `E-BUDGET` and `E-RUST`, with the feature set. Files are relative to the vendor
    /// root; a count below its budget points at the budget entry.
    pub problems: Vec<Problem>,
    /// One line per file with unsafe sites or a budget, and the total.
    pub notes: Vec<String>,
    /// The FFI boundaries of the feature, relative to its directory.
    pub ffi: Vec<String>,
    /// Whether every Rust source of the feature was counted: false when the scan stopped
    /// at an `E-RUST` problem (a source that cannot be found or read, FFI boundaries or a
    /// source path that breaks the rules), so that `counts` is not the feature's.
    pub complete: bool,
}

/// What the paths of one feature's sources give.
#[derive(Debug, Default)]
pub struct Paths {
    /// `E-RUST`, `E-BUDGET`, `W-BUDGET-SLACK` and `W-CORE-FFI`.
    pub problems: Vec<Problem>,
    /// What the build prints: the files with counts or budgets, and the unstable interfaces.
    pub notes: Vec<String>,
    /// Why the `W-CORE-FFI` findings were not used: the plugin's answer for
    /// them broke the rules. It stands where they would.
    pub findings_broken: Option<anyhow::Error>,
}

/// Why a gate has no answer for a feature.
#[derive(Debug)]
pub enum Failed {
    /// A source could not be read: the error, in the words of the check
    /// that read it.
    Unreadable(anyhow::Error),
    /// The plugin's answer cannot be judged, or the plugin failed.
    Malformed(anyhow::Error),
}

impl Failed {
    pub fn error(self) -> anyhow::Error {
        match self {
            Failed::Unreadable(err) | Failed::Malformed(err) => err,
        }
    }
}

/// The features of one scan: those the plugin reads and those outside the
/// runtime's scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Units {
    /// The Rust runtime; `None` when no feature provides it.
    pub runtime: Option<Runtime>,
    /// The features in the runtime's scope: ID → vendor.
    pub inside: BTreeMap<String, String>,
    /// The other features: ID → vendor.
    pub outside: BTreeMap<String, String>,
}

impl Units {
    /// The features `ids` of `index`, split by the scope of its runtime,
    /// which crosses repositories with features as the scope of a plugin
    /// does. With a runtime, no feature may have the ID of the image unit
    /// of the inspect stage, which the units of a build and its record
    /// share with the features; a runtime that a repository other than
    /// lunar's provides is `vendor.not_supported`.
    pub fn of<'a>(
        index: &VendorIndex,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Units, ConfigError> {
        let runtime = rust_runtime::of(index)?;
        if let Some(runtime) = &runtime {
            rust_runtime::from_lunar(index, runtime)?;
        }
        let scope = runtime
            .as_ref()
            .map(|runtime| Scope::of_vendor(index, &runtime.vendor));
        let mut units = Units {
            runtime,
            ..Units::default()
        };
        for id in ids {
            if units.runtime.is_some() && id == crate::plugin::inspect_record::IMAGE {
                return Err(ConfigError::new(format!(
                    "feature {id} has the ID that lunar gives the linked image among the units the Rust runtime's plugin inspects"
                ))
                .with_hint("give the feature another ID (move its directory)"));
            }
            let vendor = index.vendor_of(id).to_string();
            if scope.as_ref().is_some_and(|scope| scope.sees(&vendor)) {
                units.inside.insert(id.to_string(), vendor);
            } else {
                units.outside.insert(id.to_string(), vendor);
            }
        }
        Ok(units)
    }
}

/// The scan of the features `ids` of the vendor tree `root` (indexed as
/// `index`) for a check command, with the plugin `project` loads for it;
/// the plugin is set up only when a feature is in the runtime's scope.
pub fn scan_tree<'a>(
    project: &Project,
    home: &Home,
    root: &Path,
    index: &VendorIndex,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<Scanned> {
    let units = Units::of(index, ids)?;
    if units.inside.is_empty() {
        return Scanned::new(root, ScanView::Full, units, None);
    }
    let runner = ScanRunner::new(
        project,
        index,
        ScanSetup {
            home: home.clone(),
            lunar_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lunar")),
            sandbox: None,
        },
    )?;
    Scanned::new(root, ScanView::Full, units, Some(&runner))
}

/// [`scan_tree`] of the features `ids` of `index`, which composes the
/// repository `repo`, whose tree `root` is, with the other repositories
/// with features: each feature of another repository in the runtime's
/// scope (its provider, say) is laid out from where the index read it,
/// in a directory of `home` that the answer keeps. An index of one
/// repository is [`scan_tree`] of it.
pub fn scan_composed<'a>(
    project: &Project,
    home: &Home,
    root: &Path,
    repo: &str,
    index: &VendorIndex,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<Scanned> {
    if index.parts().len() <= 1 {
        return scan_tree(project, home, root, index, ids);
    }
    let units = Units::of(index, ids)?;
    if units.inside.is_empty() {
        return Scanned::new(root, ScanView::Full, units, None);
    }
    let others: Vec<&String> = units
        .inside
        .keys()
        .filter(|id| index.repository_of(id) != repo)
        .collect();
    let mut homes = BTreeMap::new();
    let scratch = if others.is_empty() {
        None
    } else {
        let scratch =
            Scratch::new(&home.tmp_dir()?).context("cannot create a directory for the scan")?;
        let paths: Vec<String> = others
            .iter()
            .flat_map(|id| {
                index.features[id.as_str()]
                    .paths
                    .iter()
                    .map(move |path| format!("{id}/{path}"))
            })
            .collect();
        for (path, bytes) in index.read_files(&paths)? {
            let file = scratch.path().join(&path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            std::fs::write(&file, bytes)
                .with_context(|| format!("cannot write {}", file.display()))?;
        }
        for id in others {
            homes.insert(id.clone(), scratch.path().to_path_buf());
        }
        Some(scratch)
    };
    let runner = ScanRunner::new(
        project,
        index,
        ScanSetup {
            home: home.clone(),
            lunar_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lunar")),
            sandbox: None,
        },
    )?;
    let mut scanned = Scanned::in_trees(root, homes, ScanView::Full, units, Some(&runner))?;
    scanned.scratch = scratch;
    Ok(scanned)
}

/// The scan of a build: the planned features split by the runtime's
/// scope, and the plugin, checked before the build starts.
pub struct ScanJob {
    pub units: Units,
    /// `None` when no planned feature is in scope.
    pub runner: Option<ScanRunner>,
    /// The record of the last scan, for build.json.
    record: std::sync::Mutex<Option<ScanRecord>>,
    /// `[inspect]` of the runtime's plugin when it does not run (no
    /// planned feature is in scope) but a runtime is loaded: the build
    /// scans its objects and image for the markers
    /// ([`crate::build::inspect`]); `None` otherwise.
    pub markers: Option<InspectTable>,
    /// What the inspect stage of the build covered, for build.json.
    inspected: std::sync::Mutex<Inspected>,
}

impl std::fmt::Debug for ScanJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanJob")
            .field("units", &self.units)
            .field(
                "runner",
                &self.runner.as_ref().map(|r| r.plugin().name.clone()),
            )
            .finish()
    }
}

impl ScanJob {
    /// The scan of the planned features `ids` of a build of `project` from
    /// `index`: the plugin is checked here, before anything is built.
    pub fn new<'a>(
        project: &Project,
        home: &Home,
        index: &VendorIndex,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<ScanJob> {
        let units = Units::of(index, ids)?;
        let runner = if units.inside.is_empty() {
            None
        } else {
            Some(ScanRunner::new(
                project,
                index,
                ScanSetup {
                    home: home.clone(),
                    lunar_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lunar")),
                    sandbox: None,
                },
            )?)
        };
        let markers = match (&runner, &units.runtime) {
            (None, Some(runtime)) => Some(crate::plugin::inspect_table::markers_of(
                project, index, runtime,
            )?),
            _ => None,
        };
        Ok(ScanJob {
            units,
            runner,
            record: std::sync::Mutex::new(None),
            markers,
            inspected: std::sync::Mutex::default(),
        })
    }

    /// A job of `units` with `runner` and `markers`, checked by the
    /// caller (tests).
    #[cfg(test)]
    pub(crate) fn of(
        units: Units,
        runner: Option<ScanRunner>,
        markers: Option<InspectTable>,
    ) -> ScanJob {
        ScanJob {
            units,
            runner,
            record: std::sync::Mutex::new(None),
            markers,
            inspected: std::sync::Mutex::default(),
        }
    }

    /// Records that the inspect stage judged the unit `id` with `counts`.
    pub fn inspected(&self, id: &str, counts: InspectCounts) {
        if let Ok(mut inspected) = self.inspected.lock() {
            inspected.counts.insert(id.to_string(), counts);
        }
    }

    /// Records that `id`, in scope, has no unit of its own: a contributor,
    /// whose objects its host's unit holds.
    pub fn contributed(&self, id: &str) {
        if let Ok(mut inspected) = self.inspected.lock() {
            inspected.contributors.insert(id.to_string());
        }
    }

    /// The scan of the staged vendor view `view`, recorded for build.json.
    /// Each feature is read from the directory of its repository: the
    /// copy for the plugin puts the units of every repository into one
    /// tree, so the plugin reads one root as for lunar's repository alone.
    /// Features of two repositories at one path (one in the other) are
    /// refused.
    pub fn scan(&self, view: &crate::build::staged::StagedView) -> Result<Scanned> {
        self.scan_with(view, self.runner.as_ref().map(|r| r as &dyn FactSource))
    }

    /// [`ScanJob::scan`] answered by `source` (the job's runner, or a
    /// synthetic source in tests).
    pub(crate) fn scan_with(
        &self,
        view: &crate::build::staged::StagedView,
        source: Option<&dyn FactSource>,
    ) -> Result<Scanned> {
        let root = view.main();
        let ids = self.units.inside.keys().chain(self.units.outside.keys());
        let homes: BTreeMap<String, PathBuf> = ids
            .map(|id| (id, view.repo_of(id)))
            .filter(|(_, repo)| repo.dir != root)
            .map(|(id, repo)| (id.clone(), repo.dir.clone()))
            .collect();
        if let Some((inner, outer)) = colliding(view, self.units.inside.keys()) {
            return Err(crate::infra::error::ConfigError::new(format!(
                "the Rust scan of this build would read feature {inner} of repository {} inside feature {outer} of repository {}; lunar scans the features of several repositories in one tree, where each has a path of its own",
                view.repo_of(inner).id,
                view.repo_of(outer).id
            ))
            .with_code("vendor.not_supported")
            .with_hint("give the features of each repository with features paths below its own namespace")
            .with_next("lunar vendor show")
            .into());
        }
        let scanned = Scanned::in_trees(root, homes, ScanView::Staged, self.units.clone(), source)?;
        // The locked commit, or what the working tree's plugin held when
        // lunar checked it (a run refuses a plugin that changed since).
        let revision = match (scanned.output().map(|o| &o.origin), &self.runner) {
            (Some(ScanOrigin::Locked { commit }), _) => Some(commit.clone()),
            (Some(ScanOrigin::WorkingTree), Some(runner)) => Some(runner.identity().to_string()),
            _ => None,
        };
        let record = ScanRecord::of(
            self.units.runtime.as_ref().map(|r| r.feature.as_str()),
            &self.units.inside.keys().cloned().collect(),
            &self.units.outside.keys().cloned().collect(),
            scanned.output(),
            revision,
        );
        if let Ok(mut slot) = self.record.lock() {
            *slot = Some(record);
        }
        Ok(scanned)
    }

    /// Adds the record of the last scan to the build's plugin records
    /// `records` ([`crate::plugin::scan_record::insert`]); nothing before
    /// a scan.
    pub fn add_record(&self, records: &mut crate::build::PluginRecords) -> Result<()> {
        let record = self.record.lock().ok().and_then(|r| r.clone());
        let Some(record) = record else {
            return Ok(());
        };
        let plugin = self.units.runtime.as_ref().map(Runtime::plugin);
        crate::plugin::scan_record::insert(records, plugin, &record)?;
        // The inspect stage, once it judged anything: the plugin that
        // scanned inspected.
        let inspected = self.inspected.lock().map(|i| i.clone()).unwrap_or_default();
        if let (Some(plugin), Some(runner)) = (plugin, &self.runner)
            && !inspected.counts.is_empty()
        {
            crate::plugin::inspect_record::insert(
                records,
                plugin,
                &InspectRecord::of(&record, runner.provider().inspect_gates(), inspected),
            )?;
        }
        Ok(())
    }
}

/// Two of the features `ids` of different repositories of `view` where
/// one is the other or lies in it, as `(inner, outer)`: one tree cannot
/// hold both.
fn colliding<'a>(
    view: &crate::build::staged::StagedView,
    ids: impl Iterator<Item = &'a String> + Clone,
) -> Option<(&'a str, &'a str)> {
    ids.clone().find_map(|inner| {
        ids.clone()
            .find(|outer| {
                (inner == *outer || inner.starts_with(&format!("{outer}/")))
                    && view.repo_of(inner).id != view.repo_of(outer).id
            })
            .map(|outer| (inner.as_str(), outer.as_str()))
    })
}

/// One feature as the scan has it.
enum Unit<'a> {
    /// Outside the runtime's scope: not handed to the plugin.
    Outside,
    /// In scope, but kept from the plugin: lunar rejected something in it.
    Kept(&'a UnitInput),
    /// What lunar copied and the plugin answered.
    Answered(&'a UnitInput, &'a UnitAnswer),
}

/// The answer to one scan, with what the judgments need besides it.
pub struct Scanned {
    root: PathBuf,
    /// The tree of each feature that is not read from `root`, by ID.
    homes: BTreeMap<String, PathBuf>,
    units: Units,
    output: Option<ScanOutput>,
    /// The directory the features of other repositories were laid out
    /// in for the scan ([`scan_composed`]), removed with the answer.
    scratch: Option<Scratch>,
}

/// The Rust FFI boundaries of the feature in `dir`, for the plugin.
fn scan_boundaries(dir: &Path) -> Option<ScanBoundaries> {
    match boundaries(dir) {
        Ok(Ok(found)) => Some(ScanBoundaries {
            dirs: found.dirs,
            bindgen: found.bindgen,
        }),
        _ => None,
    }
}

/// The error whose chain is `chain`, outermost first.
fn chain_error(chain: &[String]) -> anyhow::Error {
    let mut links = chain.iter().rev();
    let mut err = anyhow!(links.next().cloned().unwrap_or_default());
    for link in links {
        err = err.context(link.clone());
    }
    err
}

/// The error of reading `path` that failed with `io`.
fn read_error(path: &Path, io: &str) -> anyhow::Error {
    anyhow!(io.to_string()).context(format!("read {}", path.display()))
}

/// Whether `path` is a Rust source as lunar lists them.
fn is_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| ext == "rs")
}

/// Why `rel` of `input` cannot be read as text: the I/O error, or the
/// error of bytes that are not UTF-8.
fn text_error<'a>(input: &'a UnitInput, rel: &str) -> Option<&'a str> {
    input
        .errors
        .get(rel)
        .or_else(|| input.not_utf8.get(rel))
        .map(String::as_str)
}

/// `relative` below `dir`; `dir` itself when it is empty.
fn below(dir: &Path, relative: &str) -> PathBuf {
    if relative.is_empty() {
        dir.to_path_buf()
    } else {
        dir.join(relative)
    }
}

fn describe(site: &Site) -> String {
    format!("{}: {}", site.line, site.path)
}

fn describe_all(sites: &[Site]) -> String {
    sites.iter().map(describe).collect::<Vec<_>>().join(", ")
}

/// The problem of `finding` of feature `id`, with the code it names.
fn finding_problem(id: &str, finding: &Finding) -> Problem {
    let code = code_info(&finding.code).map_or(codes::E_RUST, |info| info.code);
    let file = match &finding.file {
        Some(file) => format!("{id}/{file}"),
        None => id.to_string(),
    };
    Problem::new(code, Some(id), file, finding.message.clone())
        .at_line(finding.line.map(|line| line as usize))
}

impl Scanned {
    /// Asks `source` about the units of `units` in scope, in the vendor tree
    /// `root` as `view` sees it. `source` may be `None` only when no unit is
    /// in scope.
    pub fn new(
        root: &Path,
        view: ScanView,
        units: Units,
        source: Option<&dyn FactSource>,
    ) -> Result<Scanned> {
        Scanned::in_trees(root, BTreeMap::new(), view, units, source)
    }

    /// [`Scanned::new`] of features read from several trees: each feature
    /// that `homes` names from the tree it gives (the staged directory of
    /// its repository), every other one from `root`.
    pub fn in_trees(
        root: &Path,
        homes: BTreeMap<String, PathBuf>,
        view: ScanView,
        units: Units,
        source: Option<&dyn FactSource>,
    ) -> Result<Scanned> {
        let dir = |id: &str| homes.get(id).map_or(root, PathBuf::as_path).join(id);
        let output = if units.inside.is_empty() {
            None
        } else {
            let Some(source) = source else {
                bail!("the scan of {} has units but no plugin", root.display());
            };
            let request = ScanRequest {
                view,
                root: root.to_path_buf(),
                units: units
                    .inside
                    .iter()
                    .map(|(id, vendor)| RequestUnit {
                        id: id.clone(),
                        vendor: vendor.clone(),
                        boundaries: scan_boundaries(&dir(id)),
                    })
                    .collect(),
                homes: homes.clone(),
            };
            Some(source.facts(&request)?)
        };
        Ok(Scanned {
            root: root.to_path_buf(),
            homes,
            units,
            output,
            scratch: None,
        })
    }

    /// The directory of feature `id`: below its tree.
    fn dir(&self, id: &str) -> PathBuf {
        self.homes
            .get(id)
            .map_or(self.root.as_path(), PathBuf::as_path)
            .join(id)
    }

    pub fn units(&self) -> &Units {
        &self.units
    }

    /// The plugin's answer; `None` when no unit was in scope.
    pub fn output(&self) -> Option<&ScanOutput> {
        self.output.as_ref()
    }

    fn unit(&self, id: &str) -> Unit<'_> {
        let Some(output) = &self.output else {
            return Unit::Outside;
        };
        match output.units.iter().find(|u| u.input.id == id) {
            Some(outcome) => match &outcome.answer {
                Some(answer) => Unit::Answered(&outcome.input, answer),
                None => Unit::Kept(&outcome.input),
            },
            None => Unit::Outside,
        }
    }

    fn is_provider(&self, id: &str) -> bool {
        self.units
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_provider(id))
    }

    /// The error of a gate whose answer for `id` cannot be judged.
    fn malformed(&self, gate: &str, id: &str, kind: &str, why: &str) -> Failed {
        let (name, from) = self
            .output
            .as_ref()
            .map_or(("?", "?"), |o| (o.plugin.as_str(), o.from.as_str()));
        Failed::Malformed(anyhow!(
            "plugin {name} ({from}): {gate} on {id}: {kind}: {why}"
        ))
    }

    /// The findings of `gate` for `id`; none when the plugin does not
    /// answer the gate (its working tree's plugin.toml leaves it out).
    fn findings<'a>(
        &self,
        gate: &str,
        id: &str,
        answer: &'a UnitAnswer,
    ) -> Result<&'a [Finding], Failed> {
        match answer.gate(gate) {
            None => Ok(&[]),
            Some(GateOutcome::Findings(findings)) => Ok(findings),
            Some(GateOutcome::Failure(failure)) if failure.kind == FailureKind::Unreadable => {
                Err(Failed::Unreadable(chain_error(&failure.chain)))
            }
            Some(GateOutcome::Failure(failure)) => {
                let kind = match failure.kind {
                    FailureKind::Internal => "internal",
                    _ => "malformed",
                };
                Err(self.malformed(gate, id, kind, &failure.chain.join(": ")))
            }
            Some(GateOutcome::Malformed(why)) => Err(self.malformed(gate, id, "malformed", why)),
        }
    }

    /// Why the plugin's answer for feature `id` cannot be judged at all: a
    /// kind of fact it left out. Every kind is due for every unit, whether
    /// a judgment of that unit reads it or not, so a check reports this
    /// once for the unit instead of judging it. `None` for a feature
    /// outside the runtime's scope or kept from the plugin.
    pub fn unit_problem(&self, id: &str) -> Option<Failed> {
        let Unit::Answered(_, answer) = self.unit(id) else {
            return None;
        };
        let kind = answer.facts.missing().into_iter().next()?;
        Some(self.malformed(
            "scan",
            id,
            "malformed",
            &format!("fact {kind}: the plugin did not answer it"),
        ))
    }

    /// Each feature of the scan whose answer cannot be judged at all
    /// ([`Scanned::unit_problem`]), with its vendor, in ID order.
    pub fn unit_problems(&self) -> Vec<(&str, &str, Failed)> {
        self.units
            .inside
            .iter()
            .filter_map(|(id, vendor)| Some((id.as_str(), vendor.as_str(), self.unit_problem(id)?)))
            .collect()
    }

    /// The fact `kind` (`fact`) of `answer`, for `gate` of `id`.
    fn fact<'a, T>(
        &self,
        gate: &str,
        id: &str,
        answer: &UnitAnswer,
        kind: &str,
        fact: &'a Option<Fact<T>>,
    ) -> Result<&'a T, Failed> {
        if let Some(why) = answer.bad_facts.get(kind) {
            return Err(self.malformed(gate, id, "malformed", &format!("fact {kind}: {why}")));
        }
        match fact {
            Some(Fact::Complete { value }) => Ok(value),
            Some(Fact::Unreadable { chain }) => Err(Failed::Unreadable(chain_error(chain))),
            None => Err(self.malformed(
                gate,
                id,
                "malformed",
                &format!("fact {kind}: the plugin did not answer it"),
            )),
        }
    }

    /// The first Rust source of `input` that cannot be read as text, in
    /// path order, as an error with `dir` in front of its path.
    fn unreadable_rust(input: &UnitInput, dir: &Path) -> Option<anyhow::Error> {
        input
            .files
            .iter()
            .filter(|rel| is_rust(rel))
            .find_map(|rel| text_error(input, rel).map(|io| read_error(&dir.join(rel), io)))
    }

    /// The macro style of feature `id`: `Some` holds the first violation or
    /// source that cannot be read, in path order. Nothing for a feature
    /// that is outside the runtime's scope or kept from the plugin.
    pub fn macro_style(&self, id: &str) -> Result<Option<anyhow::Error>, Failed> {
        let Unit::Answered(input, answer) = self.unit(id) else {
            return Ok(None);
        };
        let dir = self.dir(id);
        // What lunar could not read, by path: a directory it could not list,
        // a source it could not read as text.
        let mut found: BTreeMap<PathBuf, anyhow::Error> = BTreeMap::new();
        for (rel, io) in &input.unlistable {
            found.insert(PathBuf::from(rel), read_error(&below(&dir, rel), io));
        }
        for rel in input.files.iter().filter(|rel| is_rust(rel)) {
            if let Some(io) = text_error(input, rel) {
                found.insert(PathBuf::from(rel), anyhow!(io.to_string()));
            }
        }
        let style = self.findings(MACRO_STYLE_GATE, id, answer).and_then(|_| {
            self.fact(
                MACRO_STYLE_GATE,
                id,
                answer,
                "macro_style",
                &answer.facts.macro_style,
            )
        });
        let style = match style {
            Ok(style) => style,
            Err(_) if !found.is_empty() => return Ok(found.into_values().next()),
            Err(Failed::Unreadable(err)) => return Ok(Some(err)),
            Err(failed) => return Err(failed),
        };
        for violation in &style.violations {
            found
                .entry(PathBuf::from(&violation.path))
                .or_insert_with(|| {
                    anyhow!(
                        "{}:{}: {}",
                        dir.join(&violation.path).display(),
                        violation.line,
                        violation.message
                    )
                });
        }
        Ok(found.into_values().next())
    }

    /// Whether the `macro-style` entry of feature `id` is used: the
    /// feature breaks the rule, a source of it cannot be read, or the
    /// plugin's answer cannot be judged.
    pub fn macro_style_in_use(&self, id: &str) -> bool {
        match self.unit(id) {
            Unit::Outside => false,
            Unit::Kept(_) => true,
            // An answer without a kind of fact is malformed: in use.
            Unit::Answered(..) if self.unit_problem(id).is_some() => true,
            Unit::Answered(..) => !matches!(self.macro_style(id), Ok(None)),
        }
    }

    /// The unsafe sources of feature `id` against `budget`, its `unsafe`
    /// entry. Files that `budget` lists and that do not exist are not judged
    /// here ([`super::unsafe_source::entry_problems`]).
    pub fn unsafe_scan(&self, id: &str, budget: Option<&Entry>) -> Result<Scan, Failed> {
        let mut scan = Scan::default();
        let rust_error = |file: &str, line: Option<usize>, message: String| {
            Problem::new(codes::E_RUST, Some(id), file, message).at_line(line)
        };
        let host = self.dir(id);
        let canonical = host
            .canonicalize()
            .with_context(|| format!("{id}: read {}", host.display()))
            .map_err(Failed::Unreadable)?;
        let dir = canonical.as_path();
        let mut files = Vec::new();
        scan.complete = true;
        if let Err(err) = sources(dir, &mut files) {
            scan.complete = false;
            scan.problems.push(rust_error(id, None, format!("{err:#}")));
            return Ok(scan);
        }
        let unit = self.unit(id);
        match &unit {
            Unit::Outside if !files.is_empty() => {
                let message = match &self.units.runtime {
                    Some(runtime) => format!(
                        "{id} has Rust sources, but vendor {} does not require {} directly; a vendor that uses the {} crate requires the provider's vendor directly",
                        self.units.outside.get(id).map_or("?", String::as_str),
                        runtime.vendor,
                        runtime.crate_name()
                    ),
                    None => format!(
                        "{id} has Rust sources, but no feature provides rust_runtime, so lunar cannot check them; declare [provides] rust_runtime in the manifest.toml of the feature that provides the Rust runtime"
                    ),
                };
                let code = match self.units.runtime {
                    Some(_) => codes::E_VENDOR,
                    None => codes::E_PROV,
                };
                scan.problems
                    .push(Problem::new(code, Some(id), id, message));
                scan.complete = false;
                return Ok(scan);
            }
            Unit::Kept(input) => {
                if let Some((rel, why)) = input.rejected.first() {
                    scan.problems.push(rust_error(
                        id,
                        None,
                        format!(
                            "{}: {why}; lunar copies only regular files with one link into the plugin sandbox",
                            below(&host, rel).display()
                        ),
                    ));
                }
                scan.complete = false;
                return Ok(scan);
            }
            _ => {}
        }
        if files.is_empty() && budget.is_none() {
            return Ok(scan);
        }
        let found = match boundaries(dir).map_err(Failed::Unreadable)? {
            Ok(found) => found,
            Err(message) => {
                let file = format!("{id}/build.toml");
                scan.problems.push(rust_error(&file, None, message));
                scan.complete = false;
                return Ok(scan);
            }
        };
        scan.ffi = found.dirs.clone();
        let items = budget.map(|entry| &entry.items);
        if let Some(entry) = budget.filter(|_| !found.ffi()) {
            for key in entry.items.keys() {
                if key.split('/').rev().skip(1).any(|part| part == FFI_NAME) {
                    scan.problems.push(rust_error(&entry.file, entry.line, format!(
                        "the unsafe budget lists {key}, which is in an ffi/ directory without a mod.rs; an FFI boundary is an ffi/ directory that holds a mod.rs, not ordinary sources budgeted there"
                    )));
                }
            }
        }
        // The counted files with their sites, in path order: none outside
        // the scope.
        let counted: Vec<(String, Vec<String>, Vec<u32>)> = match unit {
            Unit::Answered(input, answer) => {
                match self.unsafe_findings(id, dir, input, answer, &mut scan)? {
                    Some(counted) => counted,
                    None => return Ok(scan),
                }
            }
            _ => Vec::new(),
        };
        let mut total = 0;
        for (relative, sites, undocumented) in counted {
            let file = format!("{id}/{relative}");
            if !undocumented.is_empty() {
                let lines: Vec<String> = undocumented.iter().map(u32::to_string).collect();
                scan.problems.push(rust_error(
                    &file,
                    undocumented.first().map(|line| *line as usize),
                    format!(
                        "{relative}: {} unsafe block(s) or impl(s) without an adjacent // SAFETY: comment, at line(s) {}",
                        lines.len(),
                        lines.join(", ")
                    ),
                ));
            }
            let boundary = found.dir_of(&relative);
            let in_ffi = boundary.is_some();
            let listed = items.and_then(|items| items.get(&relative)).copied();
            // Outside an FFI boundary nothing may be unsafe; an unlisted file has budget 0.
            let limit = match (in_ffi, found.ffi()) {
                (true, _) => listed,
                (false, true) => Some(0),
                (false, false) => Some(listed.unwrap_or(0)),
            };
            let n = sites.len() as u64;
            let first = sites
                .first()
                .and_then(|s| s.split(':').next()?.parse().ok());
            let sites_text = sites.join(", ");
            let over = |message: String| {
                Problem::new(codes::E_BUDGET, Some(id), &file, message).at_line(first)
            };
            match limit {
                None => scan.problems.push(over(format!(
                    "{relative} is in the FFI boundary {}/ but not in the unsafe budget; a feature with an FFI boundary lists every file there (\"{relative}\" = {n}); {BLESS_HINT}",
                    boundary.unwrap_or_default()
                ))),
                Some(_) if found.ffi() && !in_ffi && n != 0 => scan.problems.push(over(format!(
                    "unsafe outside an FFI boundary (an ffi/ directory that holds a mod.rs): {relative}: {sites_text}"
                ))),
                Some(limit) if n > limit => {
                    let hint = if budget.is_none() {
                        "; the feature has no unsafe budget entry in its vendor's allow/unsafe.toml, so every file's budget is 0"
                    } else if listed.is_none() {
                        "; the file is not in the feature's unsafe budget, so its budget is 0"
                    } else {
                        ""
                    };
                    scan.problems.push(over(format!(
                        "{relative}: unsafe source count {n} exceeds the budget {limit}{hint}: {sites_text}; {BLESS_HINT}"
                    )));
                }
                Some(limit) if n < limit => {
                    let entry = budget.expect("only a listed file has a budget above 0");
                    scan.problems.push(
                        Problem::new(
                            codes::E_BUDGET,
                            Some(id),
                            &entry.file,
                            format!(
                                "{relative}: unsafe source count {n} is below the budget {limit}; the budget is the count: {BLESS_HINT}"
                            ),
                        )
                        .at_line(entry.line),
                    );
                }
                Some(_) => {}
            }
            if n != 0 || limit.is_some_and(|limit| limit != 0) {
                scan.notes.push(format!(
                    "{id}: unsafe {relative}: {n} (budget {})",
                    limit.map_or("none".to_string(), |limit| limit.to_string())
                ));
            }
            total += sites.len();
            scan.counts.insert(relative, sites.len());
        }
        scan.notes
            .push(format!("{id}: unsafe source total {total}"));
        Ok(scan)
    }

    /// The first pass of [`Scanned::unsafe_scan`] over the plugin's answer:
    /// what lunar cannot read up to where the source rules stopped, then the
    /// findings of the source rules, file by file. `None` when they stopped
    /// the count; else every counted file with its sites (`<line>: <token>`)
    /// and the lines of undocumented blocks.
    #[expect(
        clippy::type_complexity,
        reason = "the counted files are read once, right after"
    )]
    fn unsafe_findings(
        &self,
        id: &str,
        dir: &Path,
        input: &UnitInput,
        answer: &UnitAnswer,
        scan: &mut Scan,
    ) -> Result<Option<Vec<(String, Vec<String>, Vec<u32>)>>, Failed> {
        let rust: Vec<&str> = input
            .files
            .iter()
            .map(String::as_str)
            .filter(|rel| is_rust(rel))
            .collect();
        let answered = self.findings(UNSAFE_GATE, id, answer).and_then(|findings| {
            let sites = self.fact(
                UNSAFE_GATE,
                id,
                answer,
                "unsafe_sites",
                &answer.facts.unsafe_sites,
            )?;
            if let Some(why) = unsafe_finding_problem(findings, sites.stopped.as_deref(), &rust) {
                return Err(self.malformed(UNSAFE_GATE, id, "malformed", &why));
            }
            Ok((findings, sites))
        });
        let stopped = answered
            .as_ref()
            .ok()
            .and_then(|(_, sites)| sites.stopped.clone());
        // What lunar cannot read comes first, up to the file where the count
        // stopped.
        for rel in &rust {
            if let Some(io) = text_error(input, rel) {
                return Err(Failed::Unreadable(read_error(&dir.join(rel), io)));
            }
            if stopped.as_deref() == Some(rel) {
                break;
            }
        }
        let (findings, sites) = answered?;
        for rel in &rust {
            for finding in findings.iter().filter(|f| f.file.as_deref() == Some(rel)) {
                scan.problems.push(
                    Problem::new(
                        codes::E_RUST,
                        Some(id),
                        format!("{id}/{rel}"),
                        finding.message.clone(),
                    )
                    .at_line(finding.line.map(|line| line as usize)),
                );
            }
            if stopped.as_deref() == Some(rel) {
                scan.complete = false;
                return Ok(None);
            }
        }
        // In lunar's path order, not the plugin's: the facts list the same
        // files.
        Ok(Some(
            rust.iter()
                .filter_map(|rel| sites.files.iter().find(|file| file.path == *rel))
                .map(|file| {
                    (
                        file.path.clone(),
                        file.sites
                            .iter()
                            .map(|site| format!("{}: {}", site.line, site.token))
                            .collect(),
                        file.undocumented.clone(),
                    )
                })
                .collect(),
        ))
    }

    /// The kernel paths, raw bindings and unstable interfaces that the
    /// sources of feature `id` name, against `entries`, the entries of every
    /// vendor; the runtime provider's public interface against its
    /// `lunar-kernel-api` entries.
    /// Nothing for a feature kept from the plugin: the unsafe check reports
    /// why, and its entries stay as they are.
    pub fn paths(&self, id: &str, entries: &[Entry]) -> Result<Paths, Failed> {
        let mut out = Paths::default();
        let krate = self.units.runtime.as_ref().map(Runtime::crate_name);
        let (input, answer) = match self.unit(id) {
            Unit::Answered(input, answer) => (input, answer),
            Unit::Kept(_) => return Ok(out),
            Unit::Outside => return Ok(self.outside_paths(id, entries)),
        };
        let dir = self.dir(id);
        if !input.unlistable.is_empty() {
            return Ok(out);
        }
        if let Some(err) = Self::unreadable_rust(input, &dir) {
            return Err(Failed::Unreadable(err));
        }
        let gate = KERNEL_IMPORTS_GATE;
        let findings = self.findings(gate, id, answer);
        if let Err(Failed::Unreadable(err)) = findings {
            return Err(Failed::Unreadable(err));
        }
        let core_ffi = self.fact(
            gate,
            id,
            answer,
            "core_ffi_paths",
            &answer.facts.core_ffi_paths,
        )?;
        // The copied Rust sources in lunar's path order, which orders the
        // problems; the facts list the same files.
        let rust: Vec<&str> = input
            .files
            .iter()
            .map(String::as_str)
            .filter(|rel| is_rust(rel) && !input.unread.iter().any(|u| u == rel))
            .collect();
        if self.is_provider(id) {
            let public = self.fact(
                gate,
                id,
                answer,
                "public_kernel_paths",
                &answer.facts.public_kernel_paths,
            )?;
            let allowed: Vec<&str> = of(entries, LUNAR_KERNEL_API, id)
                .filter_map(|e| e.item.as_deref())
                .collect();
            for file in rust
                .iter()
                .filter_map(|rel| public.files.iter().find(|f| f.path == *rel))
            {
                let relative = &file.path;
                let missing: Vec<Site> = file
                    .sites
                    .iter()
                    .filter(|site| !allowed.iter().any(|item| covers(item, &site.path)))
                    .cloned()
                    .collect();
                if let Some(first) = missing.first() {
                    out.problems.push(
                        Problem::new(
                            codes::E_RUST,
                            Some(id),
                            format!("{id}/{relative}"),
                            format!(
                                "{relative}: the public interface of lunar names kernel paths without a {LUNAR_KERNEL_API} entry: {}; use the lunar type, or add an entry to allow/lunar-kernel-api.toml",
                                describe_all(&missing)
                            ),
                        )
                        .at_line(Some(first.line as usize)),
                    );
                }
            }
            self.core_ffi(id, &rust, findings, core_ffi, &mut out);
            return Ok(out);
        }
        let found = match boundaries(&dir) {
            Ok(Ok(found)) => found,
            // The unsafe check reports boundaries that cannot be read.
            _ => return Ok(out),
        };
        let kernel = self.fact(gate, id, answer, "kernel_paths", &answer.facts.kernel_paths)?;
        let raw_sites = self.fact(gate, id, answer, "raw_sites", &answer.facts.raw_sites)?;
        let unstable_sites = self.fact(
            gate,
            id,
            answer,
            "unstable_paths",
            &answer.facts.unstable_paths,
        )?;
        let mut raw: BTreeMap<String, Vec<Site>> = BTreeMap::new();
        let mut unstable: Vec<(String, Site)> = Vec::new();
        for relative in &rust {
            let sites_of = |kind: &lunar_plugin_api::scan::PathSites| -> Vec<Site> {
                kind.files
                    .iter()
                    .find(|f| f.path == *relative)
                    .map(|f| f.sites.clone())
                    .unwrap_or_default()
            };
            kernel_problem(&mut out, id, relative, &sites_of(kernel), krate);
            if found.dir_of(relative).is_none() {
                raw.insert(relative.to_string(), sites_of(raw_sites));
            }
            for site in sites_of(unstable_sites) {
                unstable.push((relative.to_string(), site));
            }
        }
        let raw_budget = of(entries, RAW_OUTSIDE_FFI, id).next();
        budget_problems(&mut out, id, &raw, raw_budget, krate);
        self.core_ffi(id, &rust, findings, core_ffi, &mut out);
        for (relative, site) in &unstable {
            out.notes.push(format!(
                "{id}: unstable lunar interface {relative}:{}",
                describe(site)
            ));
        }
        Ok(out)
    }

    /// [`Scanned::paths`] of a feature outside the runtime's scope, on
    /// empty facts: what its raw binding budget lists is above the count.
    fn outside_paths(&self, id: &str, entries: &[Entry]) -> Paths {
        let mut out = Paths::default();
        let dir = self.dir(id);
        let mut files = Vec::new();
        if sources(&dir, &mut files).is_err() || self.is_provider(id) {
            return out;
        }
        let Ok(Ok(found)) = boundaries(&dir) else {
            return out;
        };
        files.sort();
        let mut raw: BTreeMap<String, Vec<Site>> = BTreeMap::new();
        for path in files {
            if let Some(relative) = path.strip_prefix(&dir).ok().and_then(Path::to_str)
                && found.dir_of(relative).is_none()
            {
                raw.insert(relative.to_string(), Vec::new());
            }
        }
        let krate = self.units.runtime.as_ref().map(Runtime::crate_name);
        budget_problems(
            &mut out,
            id,
            &raw,
            of(entries, RAW_OUTSIDE_FFI, id).next(),
            krate,
        );
        out
    }

    /// `W-CORE-FFI` of feature `id` from the plugin's findings, which must
    /// be one per source that names a C type of `core::ffi`, at its first
    /// site, in the order of the sources `rust`.
    fn core_ffi(
        &self,
        id: &str,
        rust: &[&str],
        findings: Result<&[Finding], Failed>,
        core_ffi: &lunar_plugin_api::scan::PathSites,
        out: &mut Paths,
    ) {
        let findings = match findings {
            Ok(findings) => findings,
            Err(failed) => {
                out.findings_broken = Some(failed.error());
                return;
            }
        };
        let mut problems = Vec::new();
        for relative in rust {
            let first = core_ffi
                .files
                .iter()
                .find(|f| f.path == *relative)
                .and_then(|f| f.sites.first());
            let here: Vec<&Finding> = findings
                .iter()
                .filter(|f| f.file.as_deref() == Some(*relative))
                .collect();
            let fits = match (first, here.as_slice()) {
                (None, []) => true,
                (Some(first), [one]) => {
                    one.line == Some(first.line) && one.code == codes::W_CORE_FFI
                }
                _ => false,
            };
            if !fits {
                let why = match first {
                    Some(first) => format!(
                        "{relative} names a C type of core::ffi first at line {}, which takes one W-CORE-FFI finding at that line; the plugin gave {}",
                        first.line,
                        match here.as_slice() {
                            [one] if one.code != codes::W_CORE_FFI =>
                                format!("one with code {}", one.code),
                            _ => here.len().to_string(),
                        }
                    ),
                    None => format!(
                        "{relative} names no C type of core::ffi, but the plugin gave {} W-CORE-FFI finding(s) for it",
                        here.len()
                    ),
                };
                out.findings_broken = Some(
                    self.malformed(KERNEL_IMPORTS_GATE, id, "malformed", &why)
                        .error(),
                );
                return;
            }
            // `fits` holds only findings with lunar's code: a plugin cannot
            // turn the lint into another code of its gate.
            problems.extend(here.into_iter().map(|f| finding_problem(id, f)));
        }
        if let Some(stray) = findings
            .iter()
            .find(|f| f.file.as_deref().is_none_or(|file| !rust.contains(&file)))
        {
            out.findings_broken = Some(
                self.malformed(
                    KERNEL_IMPORTS_GATE,
                    id,
                    "malformed",
                    &format!(
                        "a W-CORE-FFI finding names {}, which is not a Rust source it read",
                        stray.file.as_deref().unwrap_or(id)
                    ),
                )
                .error(),
            );
            return;
        }
        out.problems.extend(problems);
    }

    /// Whether the `lunar-kernel-api` entry `entry` still lets a path of
    /// the public interface of the feature it names through; any other
    /// entry is in use while its feature exists. A feature that cannot be
    /// read has no paths; an answer that cannot be judged, or a feature
    /// kept from the plugin, keeps the entry.
    pub fn api_in_use(&self, entry: &Entry) -> bool {
        let Some(item) = entry.item.as_deref() else {
            return true;
        };
        if entry.check != LUNAR_KERNEL_API {
            return true;
        }
        let id = entry.scope.as_str();
        let (input, answer) = match self.unit(id) {
            // An answer without a kind of fact is malformed: in use.
            Unit::Answered(..) if self.unit_problem(id).is_some() => return true,
            Unit::Answered(input, answer) => (input, answer),
            // Kept from the plugin: its paths are unknown, the entry stays.
            Unit::Kept(_) => return true,
            Unit::Outside => return false,
        };
        if !input.unlistable.is_empty() || Self::unreadable_rust(input, &self.dir(id)).is_some() {
            return false;
        }
        match self.fact(
            KERNEL_IMPORTS_GATE,
            id,
            answer,
            "public_kernel_paths",
            &answer.facts.public_kernel_paths,
        ) {
            Ok(public) => public
                .files
                .iter()
                .flat_map(|f| &f.sites)
                .any(|site| covers(item, &site.path)),
            Err(Failed::Unreadable(_)) => false,
            Err(Failed::Malformed(_)) => true,
        }
    }

    /// The findings of a gate that only reports them (`rust-order`,
    /// `lunar-prefix`, and the plugin's gates lunar does not know).
    fn reported(&self, gate: &str, id: &str, answer: &UnitAnswer) -> Result<Vec<Problem>, Failed> {
        let findings = self.findings(gate, id, answer)?;
        if SCAN_GATES.contains(&gate)
            && let Some(finding) = findings.iter().find(|f| f.file.is_none())
        {
            return Err(self.malformed(
                gate,
                id,
                "malformed",
                &format!("a finding names no file: {}", finding.message),
            ));
        }
        Ok(findings.iter().map(|f| finding_problem(id, f)).collect())
    }

    /// `W-RUST-ORDER` of feature `id`: one problem per item out of order,
    /// at its line. Nothing for the runtime provider, and nothing when the
    /// sources cannot be listed (the unsafe check reports why).
    pub fn rust_order(&self, id: &str) -> Result<Vec<Problem>, Failed> {
        if self.is_provider(id) {
            return Ok(Vec::new());
        }
        let Unit::Answered(input, answer) = self.unit(id) else {
            return Ok(Vec::new());
        };
        if !input.unlistable.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(err) = Self::unreadable_rust(input, &self.dir(id)) {
            return Err(Failed::Unreadable(err));
        }
        self.reported(RUST_ORDER_GATE, id, answer)
    }

    /// `W-LUNAR-PREFIX` of feature `id`: one problem per file name and per
    /// name of a `.c` or Rust source, at its line. The Rust sources of the
    /// runtime provider are not read.
    pub fn lunar_prefix(&self, id: &str) -> Result<Vec<Problem>, Failed> {
        let Unit::Answered(input, answer) = self.unit(id) else {
            return Ok(Vec::new());
        };
        let dir = self.dir(id);
        if let Some((rel, io)) = input
            .unlistable
            .iter()
            .min_by(|a, b| Path::new(&a.0).cmp(Path::new(&b.0)))
        {
            return Err(Failed::Unreadable(read_error(&below(&dir, rel), io)));
        }
        let rust = !self.is_provider(id);
        let read = |rel: &str| {
            rel.ends_with(".c") || rel.ends_with(".h") || (rust && rel.ends_with(".rs"))
        };
        if let Some((rel, io)) = input
            .files
            .iter()
            .filter(|rel| read(rel))
            .find_map(|rel| Some((rel, input.errors.get(rel)?)))
        {
            return Err(Failed::Unreadable(read_error(&dir.join(rel), io)));
        }
        self.reported(LUNAR_PREFIX_GATE, id, answer)
    }

    /// The findings of the plugin's scan gates that lunar does not know,
    /// each gate in the plugin's order.
    pub fn other_gates(&self, id: &str) -> Vec<Result<Vec<Problem>, Failed>> {
        let (Some(output), Unit::Answered(_, answer)) = (&self.output, self.unit(id)) else {
            return Vec::new();
        };
        output
            .gates
            .iter()
            .filter(|gate| !SCAN_GATES.contains(&gate.id.as_str()))
            .map(|gate| self.reported(&gate.id, id, answer))
            .collect()
    }
}

/// Why the `unsafe` findings `findings` do not fit the count that stopped
/// at `stopped`, over the Rust sources `rust` in path order: each names a
/// Rust source, at most two per source and two only where the count
/// stopped, none after it, and one at least where it stopped.
fn unsafe_finding_problem(
    findings: &[Finding],
    stopped: Option<&str>,
    rust: &[&str],
) -> Option<String> {
    let mut per_file: BTreeMap<&str, usize> = BTreeMap::new();
    for finding in findings {
        let Some(file) = finding.file.as_deref().filter(|file| rust.contains(file)) else {
            return Some(format!(
                "an unsafe finding names {}, which is not a Rust source of the unit",
                finding.file.as_deref().unwrap_or("no file")
            ));
        };
        if let Some(stopped) = stopped
            && Path::new(file) > Path::new(stopped)
        {
            return Some(format!(
                "an unsafe finding names {file}, after {stopped} where the count stopped"
            ));
        }
        *per_file.entry(file).or_default() += 1;
    }
    for (file, n) in &per_file {
        if *n > 2 || (*n == 2 && Some(*file) != stopped) {
            return Some(format!(
                "{file} has {n} unsafe findings; a source has at most one, and two where the count stopped"
            ));
        }
    }
    if let Some(stopped) = stopped
        && !per_file.contains_key(stopped)
    {
        return Some(format!(
            "the count stopped at {stopped}, which has no finding"
        ));
    }
    None
}

fn of<'a>(
    entries: &'a [Entry],
    check: &'a str,
    feature: &'a str,
) -> impl Iterator<Item = &'a Entry> {
    entries
        .iter()
        .filter(move |e| e.check == check && e.scope == feature)
}

/// `E-RUST` for the kernel paths `sites` of the source `relative` of a feature, at the first;
/// `krate` is the runtime's first crate.
fn kernel_problem(
    out: &mut Paths,
    feature: &str,
    relative: &str,
    sites: &[Site],
    krate: Option<&str>,
) {
    let Some(first) = sites.first() else {
        return;
    };
    let reach = match krate {
        Some(k) => {
            format!("the {k} crate, so name the {k} interface instead ({k}::…), and add to {k}")
        }
        None => "the Rust runtime, so name its interface instead, and add to it".to_string(),
    };
    out.problems.push(
        Problem::new(
            codes::E_RUST,
            Some(feature),
            format!("{feature}/{relative}"),
            format!(
                "{relative}: {} kernel crate path(s); a feature reaches the kernel through {reach} what it does not wrap yet: {}",
                sites.len(),
                describe_all(sites)
            ),
        )
        .at_line(Some(first.line as usize)),
    );
}

/// `E-BUDGET` and `W-BUDGET-SLACK` of the raw binding paths `raw` outside `ffi/` against
/// `budget`, the feature's [`RAW_OUTSIDE_FFI`] entry; `krate` is the runtime's first crate.
fn budget_problems(
    out: &mut Paths,
    feature: &str,
    raw: &BTreeMap<String, Vec<Site>>,
    budget: Option<&Entry>,
    krate: Option<&str>,
) {
    let what = format!(
        "{} or {} path(s) outside ffi/",
        rust_runtime::item(krate, "raw"),
        rust_runtime::item(krate, "bindings")
    );
    let mut problems = Vec::new();
    for (relative, sites) in raw {
        let n = sites.len() as u64;
        let listed = budget.and_then(|entry| entry.items.get(relative)).copied();
        let limit = listed.unwrap_or(0);
        let file = format!("{feature}/{relative}");
        if n > limit {
            let hint = if budget.is_none() {
                format!(
                    "; the feature has no {RAW_OUTSIDE_FFI} budget in its vendor's allow/, so every file's budget is 0"
                )
            } else if listed.is_none() {
                format!(
                    "; the file is not in the feature's {RAW_OUTSIDE_FFI} budget, so its budget is 0"
                )
            } else {
                String::new()
            };
            problems.push(
                Problem::new(
                    codes::E_BUDGET,
                    Some(feature),
                    &file,
                    format!(
                        "{relative}: {n} {what} exceed the {RAW_OUTSIDE_FFI} budget {limit}{hint}; move the raw binding use into an FFI boundary of the feature (an ffi/ directory that holds a mod.rs): {}",
                        describe_all(sites)
                    ),
                )
                .at_line(sites.first().map(|s| s.line as usize)),
            );
        } else if n < limit {
            let entry = budget.expect("only a listed file has a budget above 0");
            let lower = if n == 0 {
                format!("remove \"{relative}\" from the budget")
            } else {
                format!("lower the budget to {n}")
            };
            problems.push(
                Problem::new(
                    codes::W_BUDGET_SLACK,
                    Some(feature),
                    &entry.file,
                    format!(
                        "{relative}: {n} {what} is below the {RAW_OUTSIDE_FFI} budget {limit}; {lower}"
                    ),
                )
                .at_line(entry.line),
            );
        }
        if n != 0 || limit != 0 {
            out.notes.push(format!(
                "{feature}: {RAW_OUTSIDE_FFI} {relative}: {n} (budget {limit})"
            ));
        }
    }
    out.problems.extend(problems);
}

/// Checks the Rust sources of the features `features` of a build in the staged vendor view
/// `root`, which holds the `allow/` of `vendors` (`provider`: what the build knows of the Rust
/// runtime's provider), from `scanned`: the macro style, the unsafe
/// budgets, the paths the sources name, the order of their items and the names with a
/// redundant `lunar_` prefix, in C sources and file names too.
/// Fails on any error (a count that differs from its budget always, a lint such as an
/// expired entry of a selected feature unless lowered) and on budgeted files that do not exist; what is
/// not an error is returned as a line after its level with the other notes. An expired entry
/// no longer applies.
pub fn check_staged(
    view: &crate::build::staged::StagedView,
    provider: ProviderScope<'_>,
    features: &[&str],
    today: Date,
    scanned: &Scanned,
) -> Result<Vec<String>> {
    let (entries, problems) = allow::staged_entries(view, provider, today)?;
    let mut errors: Vec<String> = problems
        .iter()
        .filter(|p| p.is_error())
        .map(|p| format!("{} {}: {}", p.code, place(p), p.message))
        .collect();
    let mut notes: Vec<String> = Vec::new();
    // An expired entry no longer applies: what it exempted is reported
    // again, and W-ALLOW-EXPIRED says why.
    let selected: Vec<Entry> = entries
        .iter()
        .filter(|e| features.contains(&e.scope.as_str()))
        .cloned()
        .collect();
    for p in allow::expired(&selected, today) {
        sort_problem(
            &format!("{} {}: {}", p.code, place(&p), p.message),
            &p,
            &mut errors,
            &mut notes,
        );
    }
    let entries = allow::in_force(entries, today);
    for feature in features {
        let dir = view.join(feature);
        if let Some(failed) = scanned.unit_problem(feature) {
            return Err(failed.error());
        }
        if allow::find(&entries, MACRO_STYLE, feature).is_none()
            && let Some(err) = scanned.macro_style(feature).map_err(Failed::error)?
        {
            errors.push(format!("{} {feature}: {err:#}", codes::E_RUST));
        }
        let budget = allow::find(&entries, UNSAFE, feature);
        let mut scan = scanned
            .unsafe_scan(feature, budget)
            .map_err(Failed::error)?;
        if let Some(entry) = budget {
            scan.problems
                .extend(super::unsafe_source::entry_problems(entry, &dir)?);
        }
        let paths = scanned.paths(feature, &entries).map_err(Failed::error)?;
        if let Some(err) = paths.findings_broken {
            return Err(err);
        }
        scan.problems.extend(paths.problems);
        for entry in entries
            .iter()
            .filter(|e| e.scope == *feature && e.check == RAW_OUTSIDE_FFI)
        {
            scan.problems.extend(super::kernel_imports::entry_problems(
                entry,
                &dir,
                scanned.units.runtime.as_ref(),
            ));
        }
        scan.notes.extend(paths.notes);
        scan.problems
            .extend(scanned.rust_order(feature).map_err(Failed::error)?);
        scan.problems
            .extend(scanned.lunar_prefix(feature).map_err(Failed::error)?);
        for found in scanned.other_gates(feature) {
            scan.problems.extend(found.map_err(Failed::error)?);
        }
        for p in &scan.problems {
            let line = format!("{} {feature}: {}: {}", p.code, place(p), p.message);
            sort_problem(&line, p, &mut errors, &mut notes);
        }
        notes.extend(scan.notes);
    }
    if !errors.is_empty() {
        bail!(
            "the allow/ entries of the vendors or the Rust sources of the selected features fail their checks (entries: allow/*.toml of each vendor):\n{}",
            errors.join("\n")
        );
    }
    Ok(notes)
}

/// Puts the formatted problem `line` with the errors when `problem` is
/// one, else with the notes after its level, unless it is hidden.
fn sort_problem(line: &str, problem: &Problem, errors: &mut Vec<String>, notes: &mut Vec<String>) {
    if problem.is_error() {
        errors.push(line.to_string());
    } else if !crate::build::levels::hidden(problem.code) {
        notes.push(format!(
            "{}: {line}",
            problem.level.as_str().to_ascii_uppercase()
        ));
    }
}

fn place(problem: &Problem) -> String {
    match problem.line {
        Some(line) => format!("{}:{line}", problem.file),
        None => problem.file.clone(),
    }
}

#[cfg(test)]
#[path = "scan_tests.rs"]
pub(crate) mod tests;
