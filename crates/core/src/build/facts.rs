// SPDX-License-Identifier: Apache-2.0
//! The source facts of the features of a vendor index: what the plugin of
//! the Rust runtime answers about each feature's sources in one full scan
//! of the index's tree.
//!
//! The index marks each feature ([`FactState`]):
//! - a feature without a `.rs`, `.c` or `.h` file has no facts to read;
//! - without a Rust runtime, and outside the runtime's scope, a feature
//!   holds complete empty facts: no plugin reads it;
//! - a feature in the runtime's scope waits until [`attach`] runs the scan.
//!
//! A command that derives feature definitions attaches the facts first;
//! reading the facts of a feature that still waits is a bug of lunar.
//! A scan that fails leaves the kinds it should answer unread, with why:
//! a reader that needs one of them fails with that error.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, anyhow};
use lunar_plugin_api::scan::{
    AbiFacts, CDataSites, FacadeTable, FacadeUse, FacadeUses, Fact, GlueScans, HeaderRefs,
    HookSites, Imports, KernelTypeRoots, NativeExports, OutputUses, Parsed, PathAttrs,
    ProviderIndex, RustCrates, RustModules, RustParams, ScanFacts, ScanUnit, ScanView, TraceDecls,
};

use crate::build::index::{BUILD_FILE, CONFIG_FILE, IndexedFeature, VendorIndex};
use crate::build::manifest;
use crate::build::manifest::modinfo::SourceFacts;
use crate::build::manifest::options::{EnableDefaults, OptionType, Options};
use crate::build::rust_runtime;
use crate::config::Project;
use crate::infra::error::SharedError;
use crate::infra::home::{Home, remove_tree};
use crate::kmi::scan::{ScanJob, Scanned, Units};
use crate::plugin::scan::{FactSource, ScanOutput, ScanRunner, ScanSetup, UnitOutcome};
use crate::plugin::scan_facts;
use crate::plugin::scan_input::UnitInput;

/// Why a kind of facts has no value: the error chain, outermost first, and
/// the error itself when lunar's own error was the reason.
#[derive(Debug, Clone, Default)]
pub struct Unread {
    pub chain: Vec<String>,
    /// The error the chain was taken from, with its code and guidance;
    /// `None` for a reason in words alone (the plugin's, or a rule's).
    pub error: Option<SharedError>,
}

impl PartialEq for Unread {
    /// Two reasons are equal when they read the same.
    fn eq(&self, other: &Unread) -> bool {
        self.chain == other.chain
    }
}

impl Eq for Unread {}

impl Unread {
    /// The reason in words `chain`, outermost first.
    pub fn of_chain(chain: Vec<String>) -> Unread {
        Unread { chain, error: None }
    }

    /// The reason `error`, kept whole.
    pub fn of_error(error: anyhow::Error) -> Unread {
        Unread {
            chain: error.chain().map(ToString::to_string).collect(),
            error: Some(SharedError::new(error)),
        }
    }

    /// The error that kind `kind` was not read: the chain, outermost first.
    fn error(&self, kind: &str) -> anyhow::Error {
        let context = UnreadKind {
            kind: kind.to_string(),
        };
        if let Some(error) = &self.error {
            return anyhow::Error::new(error.clone()).context(context);
        }
        let mut chain = self.chain.iter().rev();
        let mut error = match chain.next() {
            Some(cause) => anyhow!("{cause}"),
            None => anyhow!("no reason given"),
        };
        for outer in chain {
            error = error.context(outer.clone());
        }
        error.context(context)
    }
}

/// The outer layer of the error that a kind of facts was not read.
#[derive(Debug)]
struct UnreadKind {
    kind: String,
}

impl std::fmt::Display for UnreadKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot read the {} facts of the sources", self.kind)
    }
}

/// Whether `err` says that a kind of the source facts was not read, below
/// any context: a problem of that feature, not of the command.
pub fn is_unread(err: &anyhow::Error) -> bool {
    err.downcast_ref::<UnreadKind>().is_some()
}

/// The value of what a reader rule made of one construct; lunar's error about it when it
/// is not one.
pub fn parsed<T>(parsed: &Parsed<T>) -> Result<&T> {
    match parsed {
        Parsed::Ok { value } => Ok(value),
        Parsed::Error { message } => Err(anyhow!("{message}")),
    }
}

/// One kind of facts, or why it was not read.
pub type Read<T> = Result<T, Unread>;

/// The kind `kind` of facts `read`; an error with why when it was not read.
fn need<'a, T>(kind: &str, read: &'a Read<T>) -> Result<&'a T> {
    read.as_ref().map_err(|unread| unread.error(kind))
}

/// The source facts of one feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureFacts {
    pub native_exports: Read<NativeExports>,
    pub header_refs: Read<HeaderRefs>,
    pub c_data_sites: Read<CDataSites>,
    pub imports: Read<Imports>,
    pub provider_index: Read<ProviderIndex>,
    pub bindgen_uses: Read<OutputUses>,
    pub kernel_type_roots: Read<KernelTypeRoots>,
    pub modules: Read<RustModules>,
    pub params: Read<RustParams>,
    pub crates: Read<RustCrates>,
    pub glue: Read<GlueScans>,
    pub hook_sites: Read<HookSites>,
    pub abi: Read<AbiFacts>,
    pub path_attrs: Read<PathAttrs>,
    pub trace_decls: Read<TraceDecls>,
    pub facade_uses: Read<FacadeUses>,
    pub facade_table: Read<FacadeTable>,
    /// The copied files the plugin got no text of, or no UTF-8 text.
    pub copy: CopyRecord,
    /// The features whose runtime facades the Rust sources use without a
    /// `cfg`, each with the first file and line that uses one, resolved from
    /// `facade_uses` against the runtime's facade table.
    pub facades: BTreeMap<String, (String, usize)>,
    /// The first crate of the Rust runtime whose plugin read these facts,
    /// which messages name the runtime's macros by; `None` when no plugin
    /// read them.
    pub runtime_crate: Option<String>,
}

/// What copying the files of a feature for the scan found: the files that
/// could not be read and those whose bytes are not UTF-8, each with the
/// error that reading it as text gives. Each reader of the facts judges
/// these files as it judged them when it read the files itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyRecord {
    pub errors: BTreeMap<String, String>,
    pub not_utf8: BTreeMap<String, String>,
}

impl CopyRecord {
    /// The record of the copy `input`.
    fn of(input: &UnitInput) -> CopyRecord {
        CopyRecord {
            errors: input.errors.clone(),
            not_utf8: input.not_utf8.clone(),
        }
    }

    /// Why the file `path` could not be read as text, if it could not:
    /// it could not be read, or it is not UTF-8.
    pub fn text_error(&self, path: &str) -> Option<&String> {
        self.errors.get(path).or_else(|| self.not_utf8.get(path))
    }
}

/// Why a feature that the scan's answer leaves out has no facts.
const UNANSWERED: &str = "the scan does not answer it";

/// The facts of a feature without sources.
static NO_SOURCES: LazyLock<FeatureFacts> = LazyLock::new(FeatureFacts::default);

impl Default for FeatureFacts {
    fn default() -> FeatureFacts {
        FeatureFacts::empty()
    }
}

impl FeatureFacts {
    /// The native exports, bridges and root names of the Rust files.
    pub fn native_exports(&self) -> Result<&NativeExports> {
        need("native_exports", &self.native_exports)
    }

    /// The `lunar::export_headers!` lists of the Rust files.
    pub fn header_refs(&self) -> Result<&HeaderRefs> {
        need("header_refs", &self.header_refs)
    }

    /// The C data export definitions of the C files.
    pub fn c_data_sites(&self) -> Result<&CDataSites> {
        need("c_data_sites", &self.c_data_sites)
    }

    /// The imports and bare `extern` blocks of the Rust files.
    pub fn imports(&self) -> Result<&Imports> {
        need("imports", &self.imports)
    }

    /// What the Rust files define for the features that import from them.
    pub fn provider_index(&self) -> Result<&ProviderIndex> {
        need("provider_index", &self.provider_index)
    }

    /// What the Rust files take from the bindgen output.
    pub fn bindgen_uses(&self) -> Result<&OutputUses> {
        need("bindgen_uses", &self.bindgen_uses)
    }

    /// The kernel type names the Rust files use.
    pub fn kernel_type_roots(&self) -> Result<&KernelTypeRoots> {
        need("kernel_type_roots", &self.kernel_type_roots)
    }

    /// The module macros of the Rust files.
    pub fn modules(&self) -> Result<&RustModules> {
        need("modules", &self.modules)
    }

    /// The module parameter declarations of the Rust files.
    pub fn params(&self) -> Result<&RustParams> {
        need("params", &self.params)
    }

    /// The files of each Rust crate.
    pub fn crates(&self) -> Result<&RustCrates> {
        need("crates", &self.crates)
    }

    /// The glue that the Rust files of each glue root name.
    pub fn glue(&self) -> Result<&GlueScans> {
        need("glue", &self.glue)
    }

    /// The vendor hook registrations.
    pub fn hook_sites(&self) -> Result<&HookSites> {
        need("hook_sites", &self.hook_sites)
    }

    /// The ABI surface of the Rust files.
    pub fn abi(&self) -> Result<&AbiFacts> {
        need("abi", &self.abi)
    }

    /// The `#[path]` attributes of the Rust files.
    pub fn path_attrs(&self) -> Result<&PathAttrs> {
        need("path_attrs", &self.path_attrs)
    }

    /// The trace declarations of the Rust files.
    pub fn trace_decls(&self) -> Result<&TraceDecls> {
        need("trace_decls", &self.trace_decls)
    }

    /// These facts with each file that `renames` names (from, to) under its
    /// new name: the parameters, the crates and the trace declarations, as
    /// the staged Rust roots are named.
    pub fn renamed(&self, renames: &[(String, String)]) -> FeatureFacts {
        let name = |path: &str| -> String {
            renames
                .iter()
                .find(|(from, _)| from == path)
                .map_or(path, |(_, to)| to.as_str())
                .to_string()
        };
        let mut facts = self.clone();
        if let Ok(params) = &mut facts.params {
            for file in &mut params.files {
                file.path = name(&file.path);
            }
        }
        if let Ok(crates) = &mut facts.crates {
            for krate in &mut crates.roots {
                krate.root = name(&krate.root);
                for file in &mut krate.files {
                    *file = name(file);
                }
            }
        }
        if let Ok(traces) = &mut facts.trace_decls {
            for file in &mut traces.files {
                file.path = name(&file.path);
            }
        }
        facts
    }

    /// The facts that checking the feature reads; an error with why when
    /// one of them was not read.
    pub fn checked(&self) -> Result<Checked<'_>> {
        Ok(Checked {
            modules: self.modules()?,
            params: self.params()?,
            crates: self.crates()?,
            hook_sites: self.hook_sites()?,
            abi: self.abi()?,
            path_attrs: self.path_attrs()?,
            native_exports: self.native_exports()?,
            c_data_sites: self.c_data_sites()?,
        })
    }

    /// What deriving the definition of a feature with the files `paths`
    /// starts from: the module names of its Rust roots, its imports and the
    /// facades it uses. Without Rust sources the plugin's facts are not
    /// needed.
    pub fn derivation(&self, paths: &[String]) -> Result<SourceFacts> {
        if !has_rust(paths) {
            return Ok(SourceFacts {
                facades: self.facades.clone(),
                ..SourceFacts::default()
            });
        }
        let modules = self.modules()?;
        let imports = self.imports()?;
        need("facade_uses", &self.facade_uses)?;
        Ok(SourceFacts {
            module_names: SourceFacts::module_names(modules),
            imports: SourceFacts::imports(imports),
            facades: self.facades.clone(),
        })
    }

    /// Facts in which nothing was found, every listing empty.
    pub fn empty() -> FeatureFacts {
        FeatureFacts {
            native_exports: Ok(NativeExports::default()),
            header_refs: Ok(HeaderRefs::default()),
            c_data_sites: Ok(CDataSites::default()),
            imports: Ok(Imports::default()),
            provider_index: Ok(ProviderIndex::default()),
            bindgen_uses: Ok(OutputUses::default()),
            kernel_type_roots: Ok(KernelTypeRoots::default()),
            modules: Ok(RustModules::default()),
            params: Ok(RustParams::default()),
            crates: Ok(RustCrates::default()),
            glue: Ok(GlueScans::default()),
            hook_sites: Ok(HookSites::default()),
            abi: Ok(AbiFacts::default()),
            path_attrs: Ok(PathAttrs::default()),
            trace_decls: Ok(TraceDecls::default()),
            facade_uses: Ok(FacadeUses::default()),
            facade_table: Ok(FacadeTable::default()),
            copy: CopyRecord::default(),
            facades: BTreeMap::new(),
            runtime_crate: None,
        }
    }

    /// Facts of which no kind was read, each for the reason `chain`.
    pub fn unread(chain: &[String]) -> FeatureFacts {
        FeatureFacts::unread_for(&Unread::of_chain(chain.to_vec()))
    }

    /// Facts of which no kind was read, each for the reason `unread`.
    pub fn unread_for(unread: &Unread) -> FeatureFacts {
        let why = || unread.clone();
        FeatureFacts {
            native_exports: Err(why()),
            header_refs: Err(why()),
            c_data_sites: Err(why()),
            imports: Err(why()),
            provider_index: Err(why()),
            bindgen_uses: Err(why()),
            kernel_type_roots: Err(why()),
            modules: Err(why()),
            params: Err(why()),
            crates: Err(why()),
            glue: Err(why()),
            hook_sites: Err(why()),
            abi: Err(why()),
            path_attrs: Err(why()),
            trace_decls: Err(why()),
            facade_uses: Err(why()),
            facade_table: Err(why()),
            copy: CopyRecord::default(),
            facades: BTreeMap::new(),
            runtime_crate: None,
        }
    }

    /// The facts of a scan answer `facts`, each kind of `bad` unread with
    /// why.
    pub fn of_answer(facts: &ScanFacts, bad: &BTreeMap<&'static str, String>) -> FeatureFacts {
        FeatureFacts {
            native_exports: kind("native_exports", &facts.native_exports, bad),
            header_refs: kind("header_refs", &facts.header_refs, bad),
            c_data_sites: kind("c_data_sites", &facts.c_data_sites, bad),
            imports: kind("imports", &facts.imports, bad),
            provider_index: kind("provider_index", &facts.provider_index, bad),
            bindgen_uses: kind("bindgen_uses", &facts.bindgen_uses, bad),
            kernel_type_roots: kind("kernel_type_roots", &facts.kernel_type_roots, bad),
            modules: kind("modules", &facts.modules, bad),
            params: kind("params", &facts.params, bad),
            crates: kind("crates", &facts.crates, bad),
            glue: kind("glue", &facts.glue, bad),
            hook_sites: kind("hook_sites", &facts.hook_sites, bad),
            abi: kind("abi", &facts.abi, bad),
            path_attrs: kind("path_attrs", &facts.path_attrs, bad),
            trace_decls: kind("trace_decls", &facts.trace_decls, bad),
            facade_uses: kind("facade_uses", &facts.facade_uses, bad),
            facade_table: kind("facade_table", &facts.facade_table, bad),
            copy: CopyRecord::default(),
            facades: BTreeMap::new(),
            runtime_crate: None,
        }
    }

    /// The complete empty facts of `feature` of `vendor`, which no plugin
    /// reads: every listing over its files and Rust roots.
    pub fn outside(feature: &IndexedFeature, vendor: &str) -> FeatureFacts {
        let spec = scan_facts::unit_spec(
            &feature.id,
            &feature.paths,
            feature.texts.get(BUILD_FILE).map(String::as_str),
        );
        let unit = ScanUnit {
            id: feature.id.clone(),
            vendor: vendor.to_string(),
            dir: feature.id.clone(),
            real: feature.id.clone(),
            files: feature.paths.clone(),
            unread: Vec::new(),
            boundaries: None,
            rust_roots: spec
                .as_ref()
                .map(scan_facts::rust_roots)
                .unwrap_or_default(),
            bindgen_types: Vec::new(),
            kernel_types: Vec::new(),
        };
        FeatureFacts::of_answer(&scan_facts::empty_facts(&unit), &BTreeMap::new())
    }
}

/// The kind `name` of an answer: unread when `bad` lists it or the plugin
/// could not read it.
fn kind<T: Clone>(
    name: &'static str,
    fact: &Option<Fact<T>>,
    bad: &BTreeMap<&'static str, String>,
) -> Read<T> {
    if let Some(why) = bad.get(name) {
        return Err(Unread::of_chain(vec![why.clone()]));
    }
    match fact {
        Some(Fact::Complete { value }) => Ok(value.clone()),
        Some(Fact::Unreadable { chain }) => Err(Unread::of_chain(chain.clone())),
        None => Err(Unread::of_chain(vec![format!(
            "the plugin does not answer {name}"
        )])),
    }
}

/// The facts that checking a feature reads, each of them read.
#[derive(Debug, Clone, Copy)]
pub struct Checked<'a> {
    pub modules: &'a RustModules,
    pub params: &'a RustParams,
    pub crates: &'a RustCrates,
    pub hook_sites: &'a HookSites,
    pub abi: &'a AbiFacts,
    pub path_attrs: &'a PathAttrs,
    pub native_exports: &'a NativeExports,
    pub c_data_sites: &'a CDataSites,
}

/// The source facts of features, by ID.
pub type FactsById = BTreeMap<String, Arc<FeatureFacts>>;

/// The source facts of every feature of `index`; an error when one of them
/// was never attached.
pub fn by_id(index: &VendorIndex) -> Result<FactsById> {
    index
        .features
        .values()
        .map(|feature| Ok((feature.id.clone(), Arc::new(feature.facts()?.clone()))))
        .collect()
}

/// Whether the files `paths` of a feature hold a Rust source outside
/// `patches/`, whose facts the plugin reads.
pub fn has_rust(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|path| path.ends_with(".rs") && !path.starts_with("patches/"))
}

/// Where the facts of one indexed feature stand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FactState {
    /// The feature has no `.rs`, `.c` or `.h` file.
    #[default]
    None,
    /// In the Rust runtime's scope, waiting for [`attach`].
    Pending,
    Ready(Arc<FeatureFacts>),
}

impl FactState {
    /// The state of a feature with the files `paths`: waiting when it has
    /// sources.
    pub fn of(paths: &[String]) -> FactState {
        if paths.iter().any(|p| has_source(p)) {
            FactState::Pending
        } else {
            FactState::None
        }
    }

    /// Ready with the facts `facts`.
    pub fn ready(facts: FeatureFacts) -> FactState {
        FactState::Ready(Arc::new(facts))
    }
}

/// Whether `path` is a source whose facts the plugin reads.
fn has_source(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext == "rs" || ext == "c" || ext == "h")
}

impl IndexedFeature {
    /// The source facts of the feature; an error when they were never
    /// attached ([`attach`]), which is a bug of lunar.
    pub fn facts(&self) -> Result<&FeatureFacts> {
        match &self.facts {
            FactState::None => Ok(&NO_SOURCES),
            FactState::Pending => Err(anyhow!(
                "lunar bug: the source facts of {} were not read",
                self.id
            )),
            FactState::Ready(facts) => Ok(facts),
        }
    }
}

/// Settles what `index` can without a scan: without a Rust runtime every
/// waiting feature gets complete empty facts. A runtime that cannot be
/// read leaves the features waiting; [`attach`] says why.
pub fn settle(index: &mut VendorIndex) {
    if !matches!(rust_runtime::of(index), Ok(None)) {
        return;
    }
    settle_outside(index, |_| true);
}

/// Gives each waiting feature of `index` that `outside` accepts its
/// complete empty facts.
fn settle_outside(index: &mut VendorIndex, outside: impl Fn(&str) -> bool) {
    let vendors: BTreeMap<String, String> = index
        .features
        .keys()
        .map(|id| (id.clone(), index.vendor_of(id).to_string()))
        .collect();
    for feature in index.features.values_mut() {
        if !outside(&feature.id) {
            continue;
        }
        if feature.facts == FactState::Pending {
            let facts = FeatureFacts::outside(feature, &vendors[&feature.id]);
            feature.facts = FactState::ready(facts);
        }
    }
}

/// Gives each waiting feature of `index` facts of which no kind was read,
/// for the reason `error`.
fn settle_unread(index: &mut VendorIndex, error: anyhow::Error) {
    let unread = Unread::of_error(error);
    for feature in index.features.values_mut() {
        if feature.facts == FactState::Pending {
            feature.facts = FactState::ready(FeatureFacts::unread_for(&unread));
        }
    }
}

/// What [`attach`] needs to run the scan.
pub struct Setup<'a> {
    pub project: &'a Project,
    pub home: &'a Home,
}

/// Attaches the source facts of every waiting feature of `index`: one
/// full scan of the features in the Rust runtime's scope, of every
/// repository with features, by the plugin that `setup` loads, and
/// complete empty facts for the others. An index of several repositories
/// is never scanned in place: the files of its features are laid out in
/// one scratch directory, each read from its repository, and the plugin
/// reads that one tree. An index of lunar's repository alone read from a
/// working tree is scanned in place.
pub fn attach(index: &mut VendorIndex, setup: &Setup<'_>) -> Result<()> {
    if !waits(index) {
        return Ok(());
    }
    let scratch = match index.dir() {
        Some(_) if index.parts().len() <= 1 => None,
        _ => Some(Scratch::new(&setup.home.tmp_dir()?)?),
    };
    let source = |index: &VendorIndex| {
        ScanRunner::new(
            setup.project,
            index,
            ScanSetup {
                home: setup.home.clone(),
                lunar_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lunar")),
                sandbox: None,
            },
        )
    };
    attach_with(index, scratch.as_ref().map(Scratch::path), &source)
}

/// [`attach`] with the answers of the source that `source` sets up; the
/// features are laid out in `scratch` for the scan when it is given (a
/// commit's always need it), and scanned in place otherwise.
pub fn attach_with<S: FactSource>(
    index: &mut VendorIndex,
    scratch: Option<&Path>,
    source: &dyn Fn(&VendorIndex) -> Result<S>,
) -> Result<()> {
    if !waits(index) {
        return Ok(());
    }
    let units = match Units::of(index, index.features.keys().map(String::as_str)) {
        Ok(units) => units,
        Err(err) => {
            settle_unread(index, err.into());
            return Ok(());
        }
    };
    settle_outside(index, |id| units.outside.contains_key(id));
    if !waits(index) {
        return Ok(());
    }
    match scan(index, units, scratch, source) {
        Ok(output) => fill(index, &output),
        Err(err) => settle_unread(index, err),
    }
    resolve_facades(index);
    Ok(())
}

/// Attaches to the features of `index` that `scanned` covers the facts of
/// that full scan, for a command that scans them anyway: complete empty
/// facts for those outside the runtime's scope, the scan's answer for the
/// others. The features it does not cover are left unread.
pub fn attach_scanned(index: &mut VendorIndex, scanned: &Scanned) {
    if !waits(index) {
        return;
    }
    let outside = &scanned.units().outside;
    settle_outside(index, |id| outside.contains_key(id));
    match scanned.output() {
        Some(output) => fill(index, output),
        None => settle_unread(index, anyhow!(UNANSWERED)),
    }
    resolve_facades(index);
}

/// The source facts that the full scan `scanned` of features of `index` gives the feature
/// `id`: the plugin's answer, or the complete empty facts of a feature outside the runtime's
/// scope, which no plugin reads; facts that say why none was read otherwise.
pub fn of_scanned(scanned: &Scanned, index: &VendorIndex, id: &str) -> FeatureFacts {
    if let Some(vendor) = scanned.units().outside.get(id)
        && let Some(feature) = index.features.get(id)
    {
        return FeatureFacts::outside(feature, vendor);
    }
    let outcome = scanned
        .output()
        .and_then(|output| output.units.iter().find(|outcome| outcome.input.id == id));
    match outcome {
        Some(outcome) => of_outcome(
            outcome,
            index
                .runtime
                .as_ref()
                .map(rust_runtime::Runtime::crate_name),
        ),
        None => FeatureFacts::unread(&[UNANSWERED.to_string()]),
    }
}

/// The scan of the staged vendor view `view` of a build of the features
/// `ids` of `index`, run where the build stages them: the build's gates
/// take the same answer from the memo.
pub fn scan_staged(
    setup: &Setup<'_>,
    index: &VendorIndex,
    view: &crate::build::staged::StagedView,
    ids: &[String],
) -> Result<Scanned> {
    let job = ScanJob::new(
        setup.project,
        setup.home,
        index,
        ids.iter().map(String::as_str),
    )?;
    job.scan(view)
}

/// Whether a feature of `index` waits for its facts.
fn waits(index: &VendorIndex) -> bool {
    index
        .features
        .values()
        .any(|f| f.facts == FactState::Pending)
}

/// The full scan of the features `units` of `index`.
fn scan<S: FactSource>(
    index: &VendorIndex,
    units: Units,
    scratch: Option<&Path>,
    source: &dyn Fn(&VendorIndex) -> Result<S>,
) -> Result<ScanOutput> {
    let root = match (scratch, index.dir()) {
        (Some(scratch), _) => {
            lay_out(index, units.inside.keys(), scratch)?;
            scratch.to_path_buf()
        }
        (None, Some(dir)) => dir.to_path_buf(),
        (None, None) => anyhow::bail!("this vendor index has no tree to scan"),
    };
    let runner = source(index)?;
    let scanned = Scanned::new(&root, ScanView::Full, units, Some(&runner))?;
    scanned
        .output()
        .cloned()
        .ok_or_else(|| anyhow!("the scan of {} answered nothing", root.display()))
}

/// Writes the files of the features `ids` of `index` below `dest`.
fn lay_out<'a>(
    index: &VendorIndex,
    ids: impl Iterator<Item = &'a String>,
    dest: &Path,
) -> Result<()> {
    let paths: Vec<String> = ids
        .flat_map(|id| {
            index.features[id]
                .paths
                .iter()
                .map(move |p| format!("{id}/{p}"))
        })
        .collect();
    for (path, bytes) in index.read_files(&paths)? {
        let file = dest.join(&path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&file, bytes).with_context(|| format!("cannot write {}", file.display()))?;
    }
    Ok(())
}

/// The prefix of a `cfg` that names a Kconfig symbol.
const CONFIG_PREFIX: &str = "CONFIG_";

/// The feature of each facade item of the runtime crates that a `cfg` of
/// exactly `CONFIG_<SYM>` gates, where `<SYM>` is the enable symbol of
/// exactly one feature of `index`; `table` is the runtime's facade table.
/// Keyed by crate and item.
fn facade_owners(index: &VendorIndex, table: &FacadeTable) -> BTreeMap<(String, String), String> {
    let mut owners: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for feature in index.features.values() {
        if let Some(symbol) = enable_symbol(index, feature) {
            owners.entry(symbol).or_default().push(&feature.id);
        }
    }
    let mut found = BTreeMap::new();
    for item in &table.items {
        let Some(symbol) = item
            .cfg
            .as_deref()
            .and_then(|c| c.strip_prefix(CONFIG_PREFIX))
        else {
            continue;
        };
        if let Some([owner]) = owners.get(symbol).map(Vec::as_slice) {
            found.insert((item.krate.clone(), item.name.clone()), owner.to_string());
        }
    }
    found
}

/// The enable symbol of `feature` of `index`; `None` without one.
fn enable_symbol(index: &VendorIndex, feature: &IndexedFeature) -> Option<String> {
    let text = feature.texts.get(CONFIG_FILE)?;
    let defaults = EnableDefaults {
        kind: Some(OptionType::Bool),
        ..manifest::enable_defaults(&feature.id, None, manifest::vendor_in(index, &feature.id))
    };
    let options = Options::parse_with(text, &defaults).ok()?;
    options.get("enable").map(|option| option.symbol.clone())
}

/// The features whose facades the facade uses `uses` of feature `id` show
/// it needs, by `owners` ([`facade_owners`]): an ungated use in a file that
/// a Rust root reaches without a `cfg`. Each with the first use, in file
/// and line order; the feature itself left out.
fn facades(
    id: &str,
    uses: &FacadeUses,
    owners: &BTreeMap<(String, String), String>,
) -> BTreeMap<String, (String, usize)> {
    let mut found = BTreeMap::new();
    for file in &uses.files {
        if file.reach.as_deref() != Some(&[]) {
            continue;
        }
        let mut ungated: Vec<&FacadeUse> =
            file.uses.iter().filter(|u| u.gates.is_empty()).collect();
        ungated.sort_by_key(|u| u.line);
        for found_use in ungated {
            let key = (found_use.krate.clone(), found_use.item.clone());
            let Some(owner) = owners.get(&key).filter(|owner| *owner != id) else {
                continue;
            };
            found
                .entry(owner.clone())
                .or_insert_with(|| (file.path.clone(), found_use.line as usize));
        }
    }
    found
}

/// The facade table of the Rust runtime of `index`, from the facts of its
/// provider; empty without a runtime; an error with why when it was not
/// read.
fn facade_table(index: &VendorIndex) -> Result<FacadeTable> {
    let Some(runtime) = rust_runtime::of(index)? else {
        return Ok(FacadeTable::default());
    };
    let Some(provider) = index.features.get(&runtime.feature) else {
        return Ok(FacadeTable::default());
    };
    Ok(need("facade_table", &provider.facts()?.facade_table)?.clone())
}

/// Resolves the facade uses of each feature of `index` whose facts are
/// ready into the features they need ([`FeatureFacts::facades`]). A table
/// that cannot be read leaves the facade uses of every feature unread.
fn resolve_facades(index: &mut VendorIndex) {
    let owners = facade_table(index)
        .map(|table| facade_owners(index, &table))
        .map_err(Unread::of_error);
    for feature in index.features.values_mut() {
        let FactState::Ready(facts) = &mut feature.facts else {
            continue;
        };
        let Ok(uses) = &facts.facade_uses else {
            continue;
        };
        if uses.files.is_empty() {
            continue;
        }
        let facts = Arc::make_mut(facts);
        match &owners {
            Ok(owners) => {
                let found = match &facts.facade_uses {
                    Ok(uses) => facades(&feature.id, uses, owners),
                    Err(_) => continue,
                };
                facts.facades = found;
            }
            Err(unread) => {
                facts.facade_uses = Err(unread.clone());
            }
        }
    }
}

/// The source facts of the features `ids` of `index` in the staged vendor
/// view that `scanned` answers: each unit's answer, with the facades it
/// uses resolved against `index`; the facts of the index for a feature the
/// scan does not read. An error when a feature of `index` has no facts.
pub fn staged(index: &VendorIndex, scanned: &Scanned, ids: &[String]) -> Result<FactsById> {
    let owners = facade_table(index)
        .map(|table| facade_owners(index, &table))
        .map_err(Unread::of_error);
    let mut found = FactsById::new();
    for id in ids {
        let Some(feature) = index.features.get(id) else {
            continue;
        };
        let outcome = scanned
            .output()
            .and_then(|output| output.units.iter().find(|u| u.input.id == *id));
        let Some(outcome) = outcome else {
            found.insert(id.clone(), Arc::new(feature.facts()?.clone()));
            continue;
        };
        let mut facts = of_outcome(
            outcome,
            index
                .runtime
                .as_ref()
                .map(rust_runtime::Runtime::crate_name),
        );
        if let Ok(uses) = &facts.facade_uses
            && !uses.files.is_empty()
        {
            match &owners {
                Ok(owners) => facts.facades = facades(id, uses, owners),
                Err(unread) => {
                    facts.facade_uses = Err(unread.clone());
                }
            }
        }
        found.insert(id.clone(), Arc::new(facts));
    }
    Ok(found)
}

/// Gives each waiting feature of `index` its facts from `output`.
fn fill(index: &mut VendorIndex, output: &ScanOutput) {
    let runtime_crate = index
        .runtime
        .as_ref()
        .map(|runtime| runtime.crate_name().to_string());
    for outcome in &output.units {
        let Some(feature) = index.features.get_mut(&outcome.input.id) else {
            continue;
        };
        if feature.facts != FactState::Pending {
            continue;
        }
        feature.facts = FactState::ready(of_outcome(outcome, runtime_crate.as_deref()));
    }
    // A unit the answer leaves out is not read either.
    settle_unread(index, anyhow!(UNANSWERED));
}

/// The facts of one unit of a scan. The index listed every directory of a
/// feature and read every file before the plugin did, and what it could not
/// read failed the command with its path: anything the copy could not
/// list, look at or read leaves every kind unread, for the error of the
/// first in path order. A unit with something rejected was not handed to
/// the plugin. `runtime_crate` is the first crate of the runtime whose
/// plugin answered.
fn of_outcome(outcome: &UnitOutcome, runtime_crate: Option<&str>) -> FeatureFacts {
    let input = &outcome.input;
    if let Some((path, err)) = unread_copy(input) {
        let path = match path.as_str() {
            "" => input.host.clone(),
            path => input.host.join(path),
        };
        return FeatureFacts {
            copy: CopyRecord::of(input),
            ..FeatureFacts::unread(&[format!("cannot read {}", path.display()), err.clone()])
        };
    }
    match &outcome.answer {
        Some(answer) => FeatureFacts {
            copy: CopyRecord::of(input),
            runtime_crate: runtime_crate.map(str::to_string),
            ..FeatureFacts::of_answer(&answer.facts, &answer.bad_facts)
        },
        None => FeatureFacts::unread(&[format!(
            "lunar did not hand {} to the plugin: something in it was rejected",
            outcome.input.id
        )]),
    }
}

/// The first path of the copy `input`, in path order, that it could not
/// list or read, with its error.
fn unread_copy(input: &UnitInput) -> Option<(&String, &String)> {
    input
        .unlistable
        .iter()
        .map(|(path, err)| (path, err))
        .chain(&input.errors)
        .min_by(|a, b| Path::new(a.0).cmp(Path::new(b.0)))
}

/// A new directory below `tmp`, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tmp: &Path) -> Result<Scratch> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = tmp.join(format!(
            "facts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = remove_tree(&dir);
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Scratch(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

#[cfg(test)]
#[path = "facts_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "facts_recorded.rs"]
pub(crate) mod recorded;
