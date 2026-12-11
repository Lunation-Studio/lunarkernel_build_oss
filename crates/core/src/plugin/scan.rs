// SPDX-License-Identifier: Apache-2.0
//! The `scan` stage: the vendor plugin that the Rust runtime names reads
//! copies of feature directories in the sandbox and answers, per unit,
//! one entry per gate and every kind of fact (protocol v2, scan; see
//! [`lunar_plugin_api::scan`]).
//!
//! [`ScanRunner::new`] checks the plugin that the runtime names before
//! anything runs or is remembered (see [`super::provider`]).
//!
//! [`ScanRunner::run`] copies the units with [`super::scan_input`], runs the
//! entry with the copy bound read-only at
//! [`lunar_plugin_api::scan::SCAN_INPUT_DIR`] unless an equal run is
//! remembered (the memo key holds the input digest), and then
//! checks the answer against the request: an answer that breaks
//! the protocol is `plugin.hook_failed`; a gate entry that names a file
//! the unit does not have, or a finding with a control character, is that
//! gate's `malformed`; a fact that does not match the copied sources is
//! reported in [`UnitAnswer::bad_facts`], and what depends on it is to be
//! judged malformed (a missing kind makes the whole unit malformed).
//!
//! Callers ask through [`FactSource`], so that tests can answer with
//! [`StaticFacts`] instead of a sandboxed plugin.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, anyhow, bail};
use lunar_plugin_api::Stage;
use lunar_plugin_api::scan::{
    Fact, Failure, Finding, SCAN_INPUT_DIR, SCAN_RESULT_LIMIT, SCAN_SCHEMA_VERSION,
    SCAN_TEXT_LIMIT, SCAN_TIMEOUT, ScanBoundaries, ScanContext, ScanFacts, ScanResult, ScanRuntime,
    ScanUnit, ScanView, UnitResult,
};

use crate::build::index::{VendorIndex, vendor_path};
use crate::build::rust_runtime::Runtime;
use crate::config::Project;
use crate::infra::home::Home;
use crate::infra::report::display_text;

use super::gates::Gate;
use super::hook::{HookPlugins, SANDBOX_PLUGIN_DIR, SANDBOX_RUN_DIR, hook_failed};
use super::provider::ProviderPlugin;
use super::sandbox::{Bwrap, Unavailable};
use super::scan_input::{self, ScanInput, UnitInput};
use super::{Origin, Plugin, v2};

/// What a scan needs besides the project and the index.
pub struct ScanSetup {
    pub home: Home,
    /// The running lunar, whose directory a plugin's `exec` entry may name
    /// and whose sandbox probe helper it is.
    pub lunar_exe: PathBuf,
    /// The sandbox, when the caller probed it already; `None` probes.
    pub sandbox: Option<Result<Bwrap, Unavailable>>,
}

/// One scan: the units of one tree, which lunar copies for the plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRequest {
    pub view: ScanView,
    /// The vendor tree to read: the tree a check command reads, or the
    /// staged vendor directory of a build. Unit IDs are relative to it.
    pub root: PathBuf,
    /// The units, each once.
    pub units: Vec<RequestUnit>,
    /// The tree each unit is read from when it is not `root`, by ID: the
    /// staged directory of its repository, in a build whose units come
    /// from several repositories with features. The copy puts every unit
    /// into one tree all the same, so the plugin reads one root.
    pub homes: BTreeMap<String, PathBuf>,
}

impl ScanRequest {
    /// The vendor tree that unit `id` is read from: its home, else `root`.
    pub fn tree_of(&self, id: &str) -> &Path {
        self.homes
            .get(id)
            .map_or(self.root.as_path(), PathBuf::as_path)
    }
}

/// One unit of a [`ScanRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestUnit {
    /// The feature ID.
    pub id: String,
    /// The feature's vendor.
    pub vendor: String,
    /// Its Rust FFI boundaries, as lunar works them out; `None` when it
    /// cannot.
    pub boundaries: Option<ScanBoundaries>,
}

/// Where the plugin that answered comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOrigin {
    /// Extracted from the vendor commit that lunar.lock locks.
    Locked { commit: String },
    /// Read in place from a vendor working tree (`--vendor-dir`).
    WorkingTree,
}

impl ScanOrigin {
    pub(super) fn of(plugin: &Plugin) -> ScanOrigin {
        match &plugin.origin {
            Origin::Vendor { commit, .. } if !commit.is_empty() => ScanOrigin::Locked {
                commit: commit.clone(),
            },
            _ => ScanOrigin::WorkingTree,
        }
    }

    /// `locked <commit>` or `working-tree`.
    pub fn label(&self) -> String {
        match self {
            ScanOrigin::Locked { commit } => format!("locked {commit}"),
            ScanOrigin::WorkingTree => "working-tree".to_string(),
        }
    }
}

/// The answer to a [`ScanRequest`], reconciled.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanOutput {
    /// The plugin's name.
    pub plugin: String,
    /// The plugin's origin label (`vendor:<id>`).
    pub from: String,
    pub origin: ScanOrigin,
    /// The gates asked, in the order of the context.
    pub gates: Vec<Gate>,
    /// The digest of the copied input ([`scan_input::digest`]).
    pub digest: String,
    /// One per unit of the request, by ID.
    pub units: Vec<UnitOutcome>,
}

/// What lunar copied of one unit and what the plugin answered for it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitOutcome {
    pub input: UnitInput,
    /// `None` when the unit was not handed to the plugin: something in it
    /// was rejected ([`UnitInput::handed`]).
    pub answer: Option<UnitAnswer>,
}

/// The plugin's answer for one unit.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitAnswer {
    /// One per gate of [`ScanOutput::gates`], in that order.
    pub gates: Vec<(String, GateOutcome)>,
    /// The facts as the plugin answered them.
    pub facts: ScanFacts,
    /// The kinds of facts ([`lunar_plugin_api::scan::FACT_KINDS`]) that are missing or do not match
    /// the copied sources, with why: what depends on one is malformed.
    pub bad_facts: BTreeMap<&'static str, String>,
}

impl UnitAnswer {
    /// The outcome of gate `id`.
    pub fn gate(&self, id: &str) -> Option<&GateOutcome> {
        self.gates
            .iter()
            .find(|(gate, _)| gate == id)
            .map(|(_, o)| o)
    }
}

/// What one gate answered for one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// Its findings, each with a code of the gate and a file of the unit.
    Findings(Vec<Finding>),
    /// Why the gate could not answer.
    Failure(Failure),
    /// The entry broke a rule lunar checks per gate, with why: the gate is
    /// judged malformed.
    Malformed(String),
}

/// Where scan answers come from: the plugin ([`ScanRunner`]), or a
/// synthetic source in tests ([`StaticFacts`]).
pub trait FactSource {
    /// The reconciled answer to `request`.
    fn facts(&self, request: &ScanRequest) -> Result<ScanOutput>;
}

/// The validated scan plugin for one build.
pub struct ScanRunner {
    provider: ProviderPlugin,
    /// The vendor roots' `allow/` directories, relative to the vendor tree.
    protected: Vec<String>,
}

impl ScanRunner {
    /// The scan plugin of a build of `project` from `index`, checked in the
    /// order of [`super::provider`].
    pub fn new(project: &Project, index: &VendorIndex, setup: ScanSetup) -> Result<ScanRunner> {
        let provider = ProviderPlugin::new(project, index, setup)?;
        Ok(ScanRunner::of(provider, index))
    }

    /// [`ScanRunner::new`] from step 2 on, with the project's own plugins
    /// `own` and the plugins with hooks `plugins` already found.
    pub fn with_plugins(
        setup: ScanSetup,
        index: &VendorIndex,
        runtime: Runtime,
        own: &[Plugin],
        plugins: HookPlugins,
    ) -> Result<ScanRunner> {
        let provider = ProviderPlugin::with_plugins(setup, runtime, own, plugins)?;
        Ok(ScanRunner::of(provider, index))
    }

    fn of(provider: ProviderPlugin, index: &VendorIndex) -> ScanRunner {
        let protected = index
            .vendors
            .iter()
            .map(|v| vendor_path(v, crate::allow::ALLOW_DIR))
            .collect();
        ScanRunner {
            provider,
            protected,
        }
    }

    /// The checked plugin, which answers the generate stage too.
    pub fn provider(&self) -> &ProviderPlugin {
        &self.provider
    }

    /// The content key of the plugin's directory that lunar checked: the
    /// revision of a working tree's plugin in the build record.
    pub fn identity(&self) -> &str {
        self.provider.identity()
    }

    /// The plugin that answers.
    pub fn plugin(&self) -> &Plugin {
        self.provider.plugin()
    }

    /// The gates it answers, in the order of its lock row.
    pub fn gates(&self) -> &[Gate] {
        self.provider.gates()
    }

    pub fn origin(&self) -> &ScanOrigin {
        self.provider.origin()
    }

    /// Copies the units of `request`, runs the plugin on those it may see
    /// (or takes an equal run from the memo) and reconciles the answer.
    pub fn run(&self, request: &ScanRequest) -> Result<ScanOutput> {
        let provider = &self.provider;
        let plugin = provider.plugin();
        // What setup checked must still hold, also for a runner kept
        // between scans: the dependencies stay fetched (a memo hit or the
        // binary built earlier does not stand in for them) and the
        // directory is the one checked.
        provider.still_checked(Stage::Scan)?;
        let run = v2::RunDir::new(&provider.home, "scan", &plugin.name)?;
        let dest = run.parent.join("in");
        let mut input = copy_request(request, &self.protected, &dest)?;
        let context = context_of(
            plugin,
            request,
            &provider.runtime,
            &provider.gates,
            &mut input,
            &dest,
        )?;
        let failed = |why: &str| hook_failed(plugin, Stage::Scan, why);
        // The answer, and the memo key under which a plugin's fresh answer
        // is remembered once the directory is known not to have changed.
        let (result, fresh) = if context.units.is_empty() {
            // Nothing to read: the plugin does not start.
            (empty_answer(&context), None)
        } else {
            let bytes = serde_json::to_vec(&context)?;
            let key = memo_key(
                plugin,
                &provider.origin,
                &provider.identity,
                &provider.entry.program,
                &bytes,
                &input,
            )?;
            #[cfg(test)]
            tests::before_memo();
            let known = memo().lock().ok().and_then(|m| m.get(&key).cloned());
            match known {
                Some(result) => (result, None),
                None => {
                    #[cfg(test)]
                    tests::before_execution();
                    let sources = [(dest.clone(), PathBuf::from(SCAN_INPUT_DIR))];
                    let result = v2::Execution {
                        home: &provider.home,
                        plugin,
                        bwrap: &provider.bwrap,
                        entry: &provider.entry,
                        run: &run,
                        context: &bytes,
                        inputs: &[],
                        sources: &sources,
                        timeout: plugin.manifest.timeout.unwrap_or(SCAN_TIMEOUT),
                        result_limit: SCAN_RESULT_LIMIT,
                    }
                    .execute(
                        |bytes| {
                            serde_json::from_slice::<ScanResult>(bytes).map_err(|error| {
                                format!(
                                    "result.json is not a protocol v2 scan result: {}",
                                    display_text(&error.to_string())
                                )
                            })
                        },
                        failed,
                    )?;
                    (result, Some(key))
                }
            }
        };
        // Whoever answered, the plugin or the memo (whose key holds the
        // identity checked before the copy), the directory must still be
        // the one checked. The sandbox binds the live directory: a change
        // while the input was copied or the plugin ran means that what ran
        // may not be what lunar checked. The scan fails, and nothing is
        // remembered or recorded.
        #[cfg(test)]
        tests::before_identity();
        provider.unchanged(Stage::Scan)?;
        if let Some(key) = fresh
            && let Ok(mut memo) = memo().lock()
        {
            memo.insert(key, result.clone());
        }
        let units = reconcile(&provider.gates, &context, &input, result, &failed)?;
        Ok(ScanOutput {
            plugin: plugin.name.clone(),
            from: plugin.origin.label(),
            origin: provider.origin.clone(),
            gates: provider.gates.clone(),
            digest: input.digest,
            units,
        })
    }
}

impl FactSource for ScanRunner {
    fn facts(&self, request: &ScanRequest) -> Result<ScanOutput> {
        self.run(request)
    }
}

/// Copies the units of `request` below `dest`; a unit asked twice is an
/// error of the caller.
fn copy_request(request: &ScanRequest, protected: &[String], dest: &Path) -> Result<ScanInput> {
    let mut seen = BTreeSet::new();
    for unit in &request.units {
        if !seen.insert(unit.id.as_str()) {
            bail!("scan request asks for unit {} twice", unit.id);
        }
    }
    let ids: Vec<String> = request.units.iter().map(|u| u.id.clone()).collect();
    scan_input::copy_from(&|id: &str| request.tree_of(id), &ids, protected, dest)
}

/// The context of a scan of `input`, copied below `dest`: the units handed
/// to the plugin, by ID. It takes the bytes of the definition files out of
/// `input`, which holds none afterwards.
fn context_of(
    plugin: &Plugin,
    request: &ScanRequest,
    runtime: &ScanRuntime,
    gates: &[Gate],
    input: &mut ScanInput,
    dest: &Path,
) -> Result<ScanContext> {
    let vendor = match &plugin.origin {
        Origin::Vendor { owner, .. } => Some(owner.clone()),
        Origin::Project | Origin::Global { .. } => None,
    };
    let mut units = Vec::new();
    for unit in &mut input.units {
        let definitions = std::mem::take(&mut unit.definitions);
        if !unit.handed() {
            continue;
        }
        let asked = request
            .units
            .iter()
            .find(|u| u.id == unit.id)
            .ok_or_else(|| anyhow!("unit {} was copied but not asked for", unit.id))?;
        let real = std::fs::canonicalize(&unit.host).unwrap_or_else(|_| unit.host.clone());
        // The roots and types come from the definition files that the copy
        // read and from the copied headers, never from the live tree: a
        // build.toml that is not UTF-8 or does not parse gives none, and the
        // manifest check says why.
        let definition = |file: &str| definitions.get(file).map(Vec::as_slice);
        let build = definition(crate::build::index::BUILD_FILE)
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        let golden = definition(crate::kmi::kernel_types::FILE);
        let spec = super::scan_facts::unit_spec(&unit.id, &unit.files, build);
        let (rust_roots, bindgen_types) = match &spec {
            Some(spec) => (
                super::scan_facts::rust_roots(spec),
                super::scan_facts::bindgen_types(&dest.join(&unit.dir), spec, golden),
            ),
            None => (Vec::new(), Vec::new()),
        };
        units.push(ScanUnit {
            id: unit.id.clone(),
            vendor: asked.vendor.clone(),
            dir: unit.dir.clone(),
            real: real.display().to_string(),
            files: unit.files.clone(),
            unread: unit.unread.clone(),
            boundaries: asked.boundaries.clone(),
            rust_roots,
            bindgen_types,
            kernel_types: super::scan_facts::kernel_types(golden),
        });
    }
    units.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(ScanContext {
        schema_version: SCAN_SCHEMA_VERSION,
        stage: Stage::Scan,
        plugin: lunar_plugin_api::HookPlugin {
            name: plugin.name.clone(),
            version: plugin.manifest.version.clone(),
            dir: SANDBOX_PLUGIN_DIR.into(),
            vendor,
        },
        run: lunar_plugin_api::HookRun {
            dir: SANDBOX_RUN_DIR.into(),
        },
        view: request.view,
        runtime: runtime.clone(),
        gates: gates.iter().map(|g| g.id.clone()).collect(),
        units,
    })
}

/// The answer that every gate of `context` found nothing in any unit and
/// every fact is complete over the unit's copied files and roots with
/// nothing in them ([`super::scan_facts::empty_facts`]): what a plugin
/// answers for sources with nothing to report.
pub fn empty_answer(context: &ScanContext) -> ScanResult {
    use lunar_plugin_api::scan::{
        GateResult, MacroStyle, PathFile, PathSites, UnsafeFile, UnsafeSites,
    };
    let units = context
        .units
        .iter()
        .map(|unit| {
            let rust = copied_rust(unit);
            let paths = || Fact::Complete {
                value: PathSites {
                    files: rust
                        .iter()
                        .map(|path| PathFile {
                            path: path.to_string(),
                            sites: Vec::new(),
                        })
                        .collect(),
                },
            };
            UnitResult {
                id: unit.id.clone(),
                gates: context
                    .gates
                    .iter()
                    .map(|gate| GateResult {
                        gate: gate.clone(),
                        findings: Vec::new(),
                        failure: None,
                    })
                    .collect(),
                facts: ScanFacts {
                    unsafe_sites: Some(Fact::Complete {
                        value: UnsafeSites {
                            files: rust
                                .iter()
                                .map(|path| UnsafeFile {
                                    path: path.to_string(),
                                    ..UnsafeFile::default()
                                })
                                .collect(),
                            stopped: None,
                        },
                    }),
                    macro_style: Some(Fact::Complete {
                        value: MacroStyle::default(),
                    }),
                    raw_sites: Some(paths()),
                    kernel_paths: Some(paths()),
                    public_kernel_paths: Some(paths()),
                    unstable_paths: Some(paths()),
                    core_ffi_paths: Some(paths()),
                    ..super::scan_facts::empty_facts(unit)
                },
            }
        })
        .collect();
    ScanResult {
        schema_version: SCAN_SCHEMA_VERSION,
        units,
    }
}

/// The `.rs` files of `unit` that lunar copied, in path order.
fn copied_rust(unit: &ScanUnit) -> Vec<&str> {
    unit.files
        .iter()
        .filter(|f| {
            Path::new(f).extension().is_some_and(|ext| ext == "rs") && !unit.unread.contains(f)
        })
        .map(String::as_str)
        .collect()
}

/// The scan results of this process, by plugin identity, context and input
/// digest: the same plugin with the same context and the same copied bytes
/// answers the same, and `check --all` and `allow list` ask twice. Not
/// [`super::hook`]'s memo, whose key has no input.
fn memo() -> &'static Mutex<BTreeMap<String, ScanResult>> {
    static MEMO: OnceLock<Mutex<BTreeMap<String, ScanResult>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn memo_key(
    plugin: &Plugin,
    origin: &ScanOrigin,
    identity: &str,
    program: &Path,
    context: &[u8],
    input: &ScanInput,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in [
        plugin.name.as_bytes(),
        plugin.origin.label().as_bytes(),
        origin.label().as_bytes(),
        identity.as_bytes(),
        program.as_os_str().as_encoded_bytes(),
        context,
        input.digest.as_bytes(),
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    Ok(crate::source::content::hex(&hash.finalize()))
}

/// Why a string of the result may not reach lunar's output: longer than
/// [`SCAN_TEXT_LIMIT`], or, with `controls`, with a control character
/// other than a tab.
fn text_problem(value: &serde_json::Value, at: &str, controls: bool) -> Option<String> {
    match value {
        serde_json::Value::String(text) => {
            if text.len() > SCAN_TEXT_LIMIT {
                Some(format!(
                    "{at} is longer than {SCAN_TEXT_LIMIT} bytes: {}…",
                    display_text(&text.chars().take(80).collect::<String>())
                ))
            } else if controls && has_control(text) {
                Some(format!(
                    "{at} {} has control characters",
                    display_text(text)
                ))
            } else {
                None
            }
        }
        serde_json::Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| text_problem(item, &format!("{at}[{i}]"), controls)),
        serde_json::Value::Object(fields) => fields
            .iter()
            .find_map(|(name, item)| text_problem(item, &format!("{at}.{name}"), controls)),
        _ => None,
    }
}

/// Whether `text` holds a control character other than a tab.
fn has_control(text: &str) -> bool {
    text.chars().any(|c| c.is_control() && c != '\t')
}

/// Reconciles `result` with what `context` asked of the copy `input`: one
/// outcome per unit of `input`. `failed` makes the error of an answer
/// that breaks the protocol.
fn reconcile(
    gates: &[Gate],
    context: &ScanContext,
    input: &ScanInput,
    result: ScanResult,
    failed: &dyn Fn(&str) -> anyhow::Error,
) -> Result<Vec<UnitOutcome>> {
    if result.schema_version != SCAN_SCHEMA_VERSION {
        return Err(failed(&format!(
            "its result has schema_version {}; lunar reads {SCAN_SCHEMA_VERSION}",
            result.schema_version
        )));
    }
    // Every string is within the limit; one with a control character
    // breaks the protocol, but in a finding it makes only that gate
    // malformed (a source can put one in a message), checked per gate. The
    // values of the facts that the plugin reads from the copy itself are
    // what it read, a decoded description with a line feed included:
    // lunar compares them, and escapes them where it prints one.
    let mut value = serde_json::to_value(&result)?;
    if let Some(problem) = text_problem(&value, "result", false) {
        return Err(failed(&problem));
    }
    for unit in value["units"].as_array_mut().into_iter().flatten() {
        for gate in unit["gates"].as_array_mut().into_iter().flatten() {
            gate["findings"] = serde_json::Value::Array(Vec::new());
        }
        let facts = unit.get_mut("facts").and_then(|f| f.as_object_mut());
        for (kind, fact) in facts.into_iter().flatten() {
            let own = super::scan_facts::OWN_READ_KINDS.contains(&kind.as_str());
            if own && fact["status"] == "complete" {
                fact["value"] = serde_json::Value::Null;
            }
        }
    }
    if let Some(problem) = text_problem(&value, "result", true) {
        return Err(failed(&problem));
    }
    let mut answered: BTreeMap<String, UnitResult> = BTreeMap::new();
    for unit in result.units {
        if !context.units.iter().any(|u| u.id == unit.id) {
            return Err(failed(&format!(
                "it answers for unit {}, which lunar did not hand it",
                unit.id
            )));
        }
        if answered.contains_key(&unit.id) {
            return Err(failed(&format!("it answers for unit {} twice", unit.id)));
        }
        answered.insert(unit.id.clone(), unit);
    }
    if let Some(missing) = context.units.iter().find(|u| !answered.contains_key(&u.id)) {
        return Err(failed(&format!(
            "it does not answer for unit {}",
            missing.id
        )));
    }
    let mut out = Vec::new();
    for unit_input in &input.units {
        let Some(unit) = context.units.iter().find(|u| u.id == unit_input.id) else {
            out.push(UnitOutcome {
                input: unit_input.clone(),
                answer: None,
            });
            continue;
        };
        let answer = answered.remove(&unit.id).expect("every unit is answered");
        out.push(UnitOutcome {
            input: unit_input.clone(),
            answer: Some(unit_answer(gates, unit, answer, failed)?),
        });
    }
    Ok(out)
}

/// The answer for `unit`, checked.
fn unit_answer(
    gates: &[Gate],
    unit: &ScanUnit,
    answer: UnitResult,
    failed: &dyn Fn(&str) -> anyhow::Error,
) -> Result<UnitAnswer> {
    let id = &unit.id;
    let mut entries = BTreeMap::new();
    for entry in answer.gates {
        let Some(gate) = gates.iter().find(|g| g.id == entry.gate) else {
            return Err(failed(&format!(
                "it answers gate {} for unit {id}, which is not a gate of its lock row",
                entry.gate
            )));
        };
        if entries.contains_key(&entry.gate) {
            return Err(failed(&format!(
                "it answers gate {} for unit {id} twice",
                entry.gate
            )));
        }
        // A control character in a finding makes only this gate
        // malformed, whichever string holds it. Each finding is judged on
        // its own: a finding with a control character in its code, file or
        // message is that malformed answer, never printed raw, while a
        // clean finding whose code is outside the gate fails the hook
        // whatever the gate's other findings hold.
        let control = control_problem(&entry.findings);
        if let Some(finding) = entry
            .findings
            .iter()
            .find(|f| finding_control(f).is_none() && !gate.has_code(&f.code))
        {
            return Err(failed(&format!(
                "gate {} of unit {id} has a finding with code {}, which is not one of the gate's codes [{}]",
                gate.id,
                display_text(&finding.code),
                gate.codes.join(", ")
            )));
        }
        let outcome = match entry.failure {
            Some(_) if !entry.findings.is_empty() => {
                return Err(failed(&format!(
                    "gate {} of unit {id} has findings and a failure; an entry has one or the other",
                    gate.id
                )));
            }
            Some(failure) if failure.chain.is_empty() => {
                return Err(failed(&format!(
                    "gate {} of unit {id} has a failure with an empty chain",
                    gate.id
                )));
            }
            Some(failure) => GateOutcome::Failure(failure),
            None => match control.or_else(|| finding_problem(unit, &entry.findings)) {
                Some(why) => GateOutcome::Malformed(why),
                None => GateOutcome::Findings(entry.findings),
            },
        };
        entries.insert(entry.gate, outcome);
    }
    let mut outcomes = Vec::new();
    for gate in gates {
        let Some(outcome) = entries.remove(&gate.id) else {
            return Err(failed(&format!(
                "it does not answer gate {} for unit {id}",
                gate.id
            )));
        };
        outcomes.push((gate.id.clone(), outcome));
    }
    if let Some(kind) = unreadable_without_chain(&answer.facts) {
        return Err(failed(&format!(
            "fact {kind} of unit {id} is unreadable with an empty chain"
        )));
    }
    // lunar copied every file such a fact reads: the plugin that cannot
    // read one has failed, whatever the file holds.
    if let Some((kind, chain)) = super::scan_facts::unreadable(&answer.facts)
        .into_iter()
        .find(|(kind, _)| super::scan_facts::OWN_READ_KINDS.contains(kind))
    {
        return Err(failed(&format!(
            "it cannot read fact {kind} of unit {id}: {}",
            chain.join(": ")
        )));
    }
    let mut bad_facts = fact_problems(&answer.facts, &copied_rust(unit));
    for (kind, why) in super::scan_facts::problems(&answer.facts, unit) {
        bad_facts.entry(kind).or_insert(why);
    }
    Ok(UnitAnswer {
        gates: outcomes,
        facts: answer.facts,
        bad_facts,
    })
}

/// Why `findings` of a gate are malformed for their text: a control
/// character in a code, a file or a message, shown escaped.
fn control_problem(findings: &[Finding]) -> Option<String> {
    findings.iter().find_map(finding_control)
}

/// Why `finding` is malformed for its text: a control character in its
/// code, file or message, shown escaped.
fn finding_control(finding: &Finding) -> Option<String> {
    let texts = [
        Some(&finding.code),
        finding.file.as_ref(),
        Some(&finding.message),
    ];
    texts
        .into_iter()
        .flatten()
        .find(|t| has_control(t))
        .map(|text| format!("a finding has control characters: {}", display_text(text)))
}

/// Why `findings` of a gate of `unit`, free of control characters, are
/// malformed: a file that is not one of the unit's, or line 0.
fn finding_problem(unit: &ScanUnit, findings: &[Finding]) -> Option<String> {
    findings.iter().find_map(|finding| {
        if let Some(file) = &finding.file
            && !unit.files.contains(file)
        {
            return Some(format!(
                "a finding names {file}, which is not a file of {}",
                unit.id
            ));
        }
        (finding.line == Some(0)).then(|| {
            format!(
                "a finding at {} is at line 0; lines count from 1",
                finding.file.as_deref().unwrap_or(&unit.id)
            )
        })
    })
}

/// The first kind of fact in `facts` that is unreadable with no chain.
fn unreadable_without_chain(facts: &ScanFacts) -> Option<&'static str> {
    super::scan_facts::unreadable(facts)
        .into_iter()
        .find(|(_, chain)| chain.is_empty())
        .map(|(kind, _)| kind)
}

/// Why each kind of fact of `facts` does not match the copied `.rs` files
/// `rust` (in path order): missing, a file that is not one of them, one
/// left out where every file is listed, a file listed twice, or line 0.
fn fact_problems(facts: &ScanFacts, rust: &[&str]) -> BTreeMap<&'static str, String> {
    let mut out = BTreeMap::new();
    for kind in facts.missing() {
        out.insert(kind, "the plugin did not answer it".to_string());
    }
    let complete = |kind: &'static str, value: Option<String>, out: &mut BTreeMap<_, _>| {
        if let Some(why) = value {
            out.insert(kind, why);
        }
    };
    let paths = [
        ("raw_sites", &facts.raw_sites),
        ("kernel_paths", &facts.kernel_paths),
        ("public_kernel_paths", &facts.public_kernel_paths),
        ("unstable_paths", &facts.unstable_paths),
        ("core_ffi_paths", &facts.core_ffi_paths),
    ];
    for (kind, fact) in paths {
        if let Some(Fact::Complete { value }) = fact {
            let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
            let why = listing_problem(&listed, rust, true).or_else(|| {
                value.files.iter().find_map(|file| {
                    file.sites
                        .iter()
                        .any(|s| s.line == 0)
                        .then(|| format!("a site of {} is at line 0", file.path))
                })
            });
            complete(kind, why, &mut out);
        }
    }
    if let Some(Fact::Complete { value }) = &facts.unsafe_sites {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        let why = match &value.stopped {
            Some(stopped) if !rust.contains(&stopped.as_str()) => Some(format!(
                "it stopped at {stopped}, which is not a copied .rs file of the unit"
            )),
            Some(stopped) => listing_problem(&listed, rust, false).or_else(|| {
                listed
                    .iter()
                    .find(|path| Path::new(path) > Path::new(stopped))
                    .map(|path| format!("it lists {path}, after {stopped} where it stopped"))
            }),
            None => listing_problem(&listed, rust, true),
        }
        .or_else(|| {
            value.files.iter().find_map(|file| {
                (file.sites.iter().any(|s| s.line == 0) || file.undocumented.contains(&0))
                    .then(|| format!("a site of {} is at line 0", file.path))
            })
        });
        complete("unsafe_sites", why, &mut out);
    }
    if let Some(Fact::Complete { value }) = &facts.macro_style {
        let mut seen = BTreeSet::new();
        let why = value.violations.iter().find_map(|v| {
            if !rust.contains(&v.path.as_str()) {
                Some(format!(
                    "a violation names {}, which is not a copied .rs file of the unit",
                    v.path
                ))
            } else if v.line == 0 {
                Some(format!("a violation of {} is at line 0", v.path))
            } else if !seen.insert(v.path.as_str()) {
                Some(format!("{} has more than one violation", v.path))
            } else {
                None
            }
        });
        complete("macro_style", why, &mut out);
    }
    out
}

/// Why the paths `listed` of a fact do not match the copied `.rs` files
/// `rust`: one listed twice or not among them, or, when `every`, one of
/// them left out.
fn listing_problem(listed: &[&str], rust: &[&str], every: bool) -> Option<String> {
    let mut seen = BTreeSet::new();
    for path in listed {
        if !rust.contains(path) {
            return Some(format!(
                "it lists {path}, which is not a copied .rs file of the unit"
            ));
        }
        if !seen.insert(*path) {
            return Some(format!("it lists {path} twice"));
        }
    }
    if every && let Some(left) = rust.iter().find(|path| !seen.contains(*path)) {
        return Some(format!("it leaves out {left}"));
    }
    None
}

/// A [`FactSource`] that answers with a function instead of a plugin, for
/// tests of what lunar judges from the facts: it copies the units as the
/// runner does and reconciles the function's answer the same way, with
/// no sandbox.
pub struct StaticFacts<F: Fn(&ScanContext) -> ScanResult> {
    pub home: Home,
    /// The plugin the answer pretends to come from.
    pub plugin: Plugin,
    pub gates: Vec<Gate>,
    pub runtime: ScanRuntime,
    /// The `allow/` directories of the vendor roots, relative to the tree.
    pub protected: Vec<String>,
    /// The answer to a context; [`empty_answer`] answers that nothing was
    /// found.
    pub answer: F,
}

impl<F: Fn(&ScanContext) -> ScanResult> FactSource for StaticFacts<F> {
    fn facts(&self, request: &ScanRequest) -> Result<ScanOutput> {
        let run = v2::RunDir::new(&self.home, "scan", &self.plugin.name)?;
        let dest = run.parent.join("in");
        let mut input = copy_request(request, &self.protected, &dest)?;
        let context = context_of(
            &self.plugin,
            request,
            &self.runtime,
            &self.gates,
            &mut input,
            &dest,
        )?;
        let result = (self.answer)(&context);
        let failed = |why: &str| hook_failed(&self.plugin, Stage::Scan, why);
        let units = reconcile(&self.gates, &context, &input, result, &failed)?;
        let origin = ScanOrigin::of(&self.plugin);
        Ok(ScanOutput {
            plugin: self.plugin.name.clone(),
            from: self.plugin.origin.label(),
            origin,
            gates: self.gates.clone(),
            digest: input.digest,
            units,
        })
    }
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
