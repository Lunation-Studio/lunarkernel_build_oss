// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use lunar_plugin_api::generate::{
    FeatureRequest, GenerateMode, GenerateObject, GenerateUnitResult,
};
use serde::{Deserialize, Serialize};

use crate::build::ext;
use crate::build::facts::{FactsById, FeatureFacts};
use crate::build::generate::{self, FeatureUnit, Generator, RuntimeUnit};
use crate::build::index::{BUILD_FILE, CONFIG_FILE, IndexedFeature};
use crate::build::manifest::objects::{BuildSpec, Flags, RUST_ROOT, contributed_root};
use crate::build::manifest::options::{OEM_HOOKS_KEY, OptionType};
use crate::build::manifest::render::{KBUILD_FILE, KCONFIG_FILE, contrib_dir};
use crate::build::manifest::{Manifest, V2Feature, Vendors};
use crate::build::pipeline::Fragment;
use crate::build::rust_runtime::Runtime;
use crate::build::staged::StagedView;
use crate::build::vendor;
use crate::config::features::Setting;
use crate::config::{
    FeatureMode, FeatureRef, Flavor, Generation, Problems, Source, is_feature_id, is_relative_path,
};
use crate::infra::error::{ConfigError, location};
use crate::infra::git;
use crate::kmi;
use crate::kmi::pins::Pins;
use crate::source::content;

/// The file that marks a directory as a feature.
pub const MANIFEST_FILE: &str = "manifest.toml";
pub(super) const LUNAR_ABI_HEADER: &str = "include/lunar/optional_abi.h";
pub const LUNAR_DIR: &str = "lunar";
pub const ANY_BRANCH: &str = "*";
const GENERATED: &str = concat!(
    "# SPDX-License-Identifier: GPL-2.0\n# ",
    crate::generated_marker!("run \"lunar build\" to regenerate"),
    "\n"
);
/// Top-level entries of a feature directory that are not copied into the
/// kernel tree: the definition, the patches (applied separately), the
/// feature's documentation (core/hooks/README.md and its Chinese copy), the
/// files the generator writes, so that no stale handwritten build file is
/// staged (kbuild prefers Kbuild over Makefile), and the committed ABI
/// baselines under [`ABI_DIR`], which the checks read from the vendor tree.
/// Only [`EXTERNAL_IMPORTS`] of them is staged, by [`stage_external_imports`].
const NOT_COPIED: &[&str] = &[
    MANIFEST_FILE,
    CONFIG_FILE,
    BUILD_FILE,
    "patches",
    "README.md",
    "README.zh-CN.md",
    KCONFIG_FILE,
    KBUILD_FILE,
    "Makefile",
    ABI_DIR,
];
/// The directory of a v2 feature's committed ABI baselines:
/// `expected-exports*.symvers`, `expected-glue.kcfi` and
/// `external-imports.symvers`.
pub const ABI_DIR: &str = "abi";
/// The symbols a module feature imports from stock modules outside the
/// build, with their CRCs (`KBUILD_EXTRA_SYMBOLS`), relative to the feature.
pub const EXTERNAL_IMPORTS: &str = "abi/external-imports.symvers";
/// The fragment that holds the config values of the builtin features.
pub const FEATURES_FRAGMENT: &str = "lunar-features";

/// A feature as the build uses it: the values of its definition the plan
/// reads, and the parsed definition that its Kconfig, Kbuild, fragment and
/// module arguments are generated from.
#[derive(Debug, Clone, Serialize)]
pub struct FeatureSpec {
    pub name: String,
    pub summary: String,
    pub modes: Vec<FeatureMode>,
    pub branches: Vec<String>,
    pub requires: Vec<String>,
    /// The stock modules it replaces (`[stock] replaces`, `true` resolved to
    /// its objects).
    pub replaces_modules: Vec<String>,
    pub headers: BTreeMap<String, String>,
    pub patches: BTreeMap<String, Vec<String>>,
    /// Exports whose CRC the feature sets on purpose, differing from the
    /// official STG; the KMI check accepts exactly these values.
    pub crc_overrides: BTreeMap<String, String>,
    /// Old names a profile may still use for this feature (read by the
    /// vendor index, which resolves them to the ID and checks them).
    pub aliases: Vec<String>,
    #[serde(skip)]
    pub v2: Arc<V2Feature>,
}

impl FeatureSpec {
    pub fn supports(&self, mode: FeatureMode) -> bool {
        self.modes.contains(&mode)
    }

    pub fn matches_branch(&self, branch: &str) -> bool {
        self.branches.iter().any(|b| b == ANY_BRANCH || b == branch)
    }

    /// The fragment lines of the feature: its `[preset]`, in written order.
    pub fn config_lines(&self) -> Vec<String> {
        // Rendered once in `load_specs`, which rejects a failure.
        self.v2.fragment_lines().unwrap_or_default()
    }
}

pub(crate) fn validate_config(config: &BTreeMap<String, String>, p: &mut Problems) {
    for (key, value) in config {
        let symbol = !key.is_empty()
            && !key.starts_with("CONFIG_")
            && key
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !symbol {
            p.push(format!(
                "config key {key:?} must be an upper-case Kconfig symbol without the CONFIG_ prefix"
            ));
        }
        if value.trim().is_empty() {
            p.push(format!("config value of {key} must not be empty"));
        } else if value.contains(['\n', '\r']) {
            // One value is one fragment line.
            p.push(format!(
                "config value of {key} must not contain a line break"
            ));
        }
    }
}

/// [`load_specs_with`] without `generate_modinfo`, with the source facts of
/// the index of `vendor_dir` as it settles them without a scan: a vendor
/// tree without a Rust runtime.
pub fn load_specs(
    vendor_dir: &Path,
    refs: &[FeatureRef],
) -> Result<BTreeMap<String, FeatureSpec>, ConfigError> {
    let index = crate::build::index::VendorIndex::from_dir(vendor_dir)
        .map_err(|err| ConfigError::many(vec![format!("{err:#}")]))?;
    let facts = crate::build::facts::by_id(&index)
        .map_err(|err| ConfigError::many(vec![format!("{err:#}")]))?;
    let runtime = index.runtime.as_ref();
    let view = StagedView::single(vendor_dir, crate::allow::vendors_of(&index));
    load_specs_with(&view, refs, false, Vendors::OnDisk { runtime }, &facts)
}

/// Loads the selected features of a staged vendor directory. `generate_modinfo` is
/// `[general] generate_modinfo` of `lunar.toml`, used when a v2 feature's
/// files are generated. The vendors of the features (for their enable
/// symbols) come from `vendors`, what their Rust sources state from the
/// source facts `facts` of that directory.
pub fn load_specs_with(
    view: &StagedView,
    refs: &[FeatureRef],
    generate_modinfo: bool,
    vendors: Vendors<'_>,
    facts: &FactsById,
) -> Result<BTreeMap<String, FeatureSpec>, ConfigError> {
    let mut problems = Vec::new();
    let mut specs = BTreeMap::new();
    for feature in refs {
        let dir = view.join(&feature.name);
        if !dir.join(MANIFEST_FILE).is_file() {
            problems.push(format!(
                "feature {}: {}/{MANIFEST_FILE} does not exist (is the feature in the vendor source?)",
                feature.name, feature.name
            ));
            continue;
        }
        let Some(facts) = facts.get(&feature.name) else {
            problems.push(format!(
                "lunar bug: the source facts of {} were not read",
                feature.name
            ));
            continue;
        };
        // A feature it names may be staged in another repository's
        // directory.
        let root_of = |target: &str| view.repo_of(target).dir.clone();
        match load_v2_in(
            &dir,
            &feature.name,
            generate_modinfo,
            vendors,
            facts,
            &root_of,
        ) {
            Ok(spec) => {
                specs.insert(feature.name.clone(), spec);
            }
            Err(list) => problems.extend(list),
        }
    }
    if problems.is_empty() {
        Ok(specs)
    } else {
        Err(ConfigError::many(problems))
    }
}

/// Parses a v2 feature directory into a [`FeatureSpec`] that carries the
/// parsed definition. The full checks (`manifest::check_selected`) run on
/// the vendor index before anything is exported; this only parses and
/// renders once so that a generation error is reported here, not halfway
/// through staging. The vendors of the feature and of the features it names
/// (for their enable symbols) come from `vendors`.
/// Fills the names that `[rust.bindgen]` of the feature `id` in `dir` derives from files
/// rather than `build.toml`: the names of its allowlisted headers and its kernel-type
/// golden. Every reader of the bindgen names needs both, not only the planner.
pub fn load_bindgen_names(
    dir: &Path,
    id: &str,
    build: &mut crate::build::manifest::BuildSpec,
) -> Result<(), String> {
    let Some(bindgen) = build.rust.as_mut().and_then(|r| r.bindgen.as_mut()) else {
        return Ok(());
    };
    if !bindgen.allowlist_file.is_empty() {
        let mut names = crate::build::manifest::bindgen_names::HeaderNames::default();
        let unmatched = names
            .scan_dir(dir, &bindgen.allowlist_file)
            .map_err(|err| format!("{id}/{BUILD_FILE}: {err}"))?;
        if !unmatched.is_empty() {
            return Err(format!(
                "{id}/{BUILD_FILE}: rust.bindgen.allowlist_file {unmatched:?} matches no header of the feature"
            ));
        }
        bindgen.file_names = names;
    }
    bindgen.kernel_types = crate::kmi::kernel_types::read(dir)
        .map_err(|err| format!("feature {id}: {err:#}"))?
        .unwrap_or_default();
    Ok(())
}

pub fn load_v2(
    dir: &Path,
    id: &str,
    generate_modinfo: bool,
    vendors: Vendors<'_>,
    facts: &Arc<FeatureFacts>,
) -> Result<FeatureSpec, Vec<String>> {
    let root = dir
        .ancestors()
        .nth(id.split('/').count())
        .expect("feature root")
        .to_path_buf();
    load_v2_in(dir, id, generate_modinfo, vendors, facts, &|_| root.clone())
}

/// [`load_v2`] with the vendor tree of each feature it names (a
/// `requires` or `optional` target, its host) from `root_of`, by that
/// feature's ID: the directory of the repository that holds it.
pub fn load_v2_in(
    dir: &Path,
    id: &str,
    generate_modinfo: bool,
    vendors: Vendors<'_>,
    facts: &Arc<FeatureFacts>,
    root_of: &dyn Fn(&str) -> PathBuf,
) -> Result<FeatureSpec, Vec<String>> {
    let read = crate::build::manifest::read_dir(dir, id, vendors, facts)
        .map_err(|err| vec![format!("feature {id}: {err:#}")])?;
    let errors = read.errors();
    if !errors.is_empty() {
        return Err(errors);
    }
    let vendor = read.vendor;
    let parsed = read.parsed;
    let (Some(manifest), Some(options), Some(build)) =
        (parsed.manifest, parsed.options, parsed.build)
    else {
        return Err(vec![format!("feature {id}: its definition does not parse")]);
    };
    let mut v2 = V2Feature {
        id: id.to_string(),
        manifest,
        options,
        build,
        vendor,
        generate_modinfo,
        contributors: Vec::new(),
        facts: facts.clone(),
    };
    load_bindgen_names(dir, id, &mut v2.build).map_err(|err| vec![err])?;
    // Resolve enable symbols from the vendor tree of each target.
    // Builds export option metadata even for unselected targets; relation
    // checks report missing/inactive selections separately.
    let mut symbols = Vec::new();
    let mut optional_symbols = Vec::new();
    for (required, optional) in v2
        .manifest
        .relations
        .requires
        .iter()
        .map(|id| (id, false))
        .chain(v2.manifest.relations.optional.iter().map(|id| (id, true)))
    {
        if !is_feature_id(required) {
            return Err(vec![format!(
                "{id}/{MANIFEST_FILE}: invalid required feature ID {required:?}"
            )]);
        }
        let symbol =
            crate::build::manifest::enable_symbol_on_disk(&root_of(required), required, vendors)
                .map_err(|err| vec![format!("{err:#}")])?;
        if let Some(symbol) = symbol {
            if optional {
                optional_symbols.push(symbol);
            } else {
                symbols.push(symbol);
            }
        }
    }
    v2.add_requires_depends(&symbols);
    v2.add_optional_depends(&optional_symbols);
    // Every contributor turns on its host's OEM hooks, whatever vendor it
    // belongs to; the host calls the contributed code only through that
    // symbol.
    if let Some(host) = v2.host().map(str::to_string) {
        if !is_feature_id(&host) {
            return Err(vec![format!(
                "{id}/{BUILD_FILE}: invalid contribute host {host:?}"
            )]);
        }
        let options = crate::build::manifest::symbols_on_disk(&root_of(&host), &host, vendors)
            .map_err(|err| vec![format!("{err:#}")])?;
        if let Some(hooks) = options.as_ref().and_then(|o| o.get(OEM_HOOKS_KEY)) {
            v2.add_selects(std::slice::from_ref(&hooks.symbol));
        }
    }
    let rendered = [
        v2.fragment_lines().map(drop),
        v2.module_args().map(drop),
        v2.files(false, "").map(drop),
        v2.modinfo_appends().map(drop),
    ];
    let errors: Vec<String> = rendered
        .into_iter()
        .filter_map(Result::err)
        .map(|err| format!("feature {id}: cannot generate its files: {err}"))
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }
    let m = &v2.manifest;
    Ok(FeatureSpec {
        name: id.to_string(),
        summary: m.name.clone(),
        modes: m.support.modes.clone(),
        branches: m.support.branches.clone(),
        requires: m.relations.requires.clone(),
        replaces_modules: v2.replaced_modules(),
        headers: m.integrate.headers.clone(),
        patches: m.integrate.patches.clone(),
        crc_overrides: m
            .kmi
            .override_crcs(crate::source::version::Date::today_utc()),
        aliases: m.aliases.clone(),
        v2: Arc::new(v2),
    })
}

impl FeatureSpec {
    /// The feature this one contributes sources to (the `host` of its
    /// `contribute` entries).
    pub fn host(&self) -> Option<&str> {
        self.v2.host()
    }
}

/// The planned features that contribute to `host` in `mode`, in plan order.
fn contributors_of<'a>(
    planned: &'a [PlannedFeature],
    host: &str,
    mode: FeatureMode,
) -> Vec<&'a FeatureSpec> {
    planned
        .iter()
        .filter(|f| f.mode == mode && f.spec.host() == Some(host))
        .map(|f| &f.spec)
        .collect()
}

/// Fails when a contributor's host is not planned in the same mode;
/// the plan-time relation check reports it first.
fn check_hosts(planned: &[PlannedFeature], mode: FeatureMode) -> Result<()> {
    for feature in planned.iter().filter(|f| f.mode == mode) {
        if let Some(host) = feature.spec.host()
            && !planned
                .iter()
                .any(|f| f.mode == mode && f.spec.name == host)
        {
            bail!(
                "feature {} contributes to {host}, which is not selected in {} mode",
                feature.spec.name,
                mode.as_str()
            );
        }
    }
    Ok(())
}

/// A feature copied into its staging directory and judged, before anything
/// is generated: its definition as staged (the Rust roots renamed), which
/// the generated sources and the contributors are added to, and what the
/// provider's plugin is to render for it.
struct Staged<'a> {
    spec: &'a FeatureSpec,
    target: PathBuf,
    generated: V2Feature,
    request: FeatureRequest,
    /// Its Rust contributors, staged below it and judged with it.
    rust_contributors: Vec<StagedContributor>,
}

/// A contributor with a Rust entry, copied below `contrib/<ID>/` of its host
/// and judged right after the host: its crate is its own generate unit
/// (the object [`BuildSpec::contributed_object`] stands for), whose
/// directory is the contributor's, so the host's unit still writes nothing
/// below `contrib/`.
struct StagedContributor {
    id: String,
    dir: PathBuf,
    /// The build description of its unit: the one object of its crate.
    build: BuildSpec,
    /// Its definition as the host's Kbuild renders it, the Rust entry's
    /// sources replaced by the staged ones once they are generated.
    v2: V2Feature,
    request: FeatureRequest,
}

/// Copies a feature into `target`, renames its Rust roots and judges what
/// it generates (its native exports or object glue, its trace events):
/// everything that can fail before a generated file is written. `pins`
/// hold the KMI values the vendors approve, read from the same staged view
/// as `view`. The contributors with a Rust entry among `contributors` are
/// staged and judged after it ([`stage_rust_contributor`]).
fn stage_copy<'a>(
    view: &StagedView,
    spec: &'a FeatureSpec,
    target: &Path,
    pins: &Pins,
    generator: &Generator<'_>,
    contributors: &[&FeatureSpec],
) -> Result<Staged<'a>> {
    vendor::copy_tree_except(&view.join(&spec.name), target, NOT_COPIED)?;
    let v2 = &spec.v2;
    stage_external_imports(&view.join(&spec.name), target)?;
    let mut generated = (**v2).clone();
    let renames = generated.build.stage_rust_roots();
    for (from, to) in &renames {
        let staged = target.join(to);
        if staged.symlink_metadata().is_ok() {
            bail!(
                "feature {}: {to}, the staged name of the Rust root {from}, already exists",
                spec.name
            );
        }
        fs::rename(target.join(from), &staged).with_context(|| {
            format!(
                "cannot stage the Rust root {from} of feature {} as {to}",
                spec.name
            )
        })?;
    }
    let exports = crate::kmi::export_gate::judge(
        target,
        &view.join(&spec.name),
        &generated,
        pins.feature(&spec.name),
        &renames,
    )?;
    let traces = crate::kmi::trace_gen::judge(
        target,
        &generated,
        &renames,
        generator.is_provider(&spec.name),
    )?;
    let request = FeatureRequest {
        objects: generated
            .build
            .object
            .iter()
            .map(|object| GenerateObject {
                name: object.get_ref().name.clone(),
                sources: object.get_ref().sources.clone(),
            })
            .collect(),
        native: exports.native,
        glue: exports.glue,
        helper_header: exports.helper_header,
        traces,
    };
    let rust_contributors = contributors
        .iter()
        .filter(|contributor| contributor.v2.build.contributed_rust().is_some())
        .map(|contributor| stage_rust_contributor(view, spec, contributor, target, pins))
        .collect::<Result<_>>()?;
    Ok(Staged {
        spec,
        target: target.to_path_buf(),
        generated,
        request,
        rust_contributors,
    })
}

/// The directory below `target`, the staging directory of `host`, of its
/// contributor `contributor`, which must not exist yet.
fn contributor_dir(
    host: &FeatureSpec,
    contributor: &FeatureSpec,
    target: &Path,
) -> Result<PathBuf> {
    let dir = target.join(contrib_dir(&contributor.name));
    if dir.symlink_metadata().is_ok() {
        bail!(
            "feature {} has {}, the directory of its contributor {}",
            host.name,
            contrib_dir(&contributor.name),
            contributor.name
        );
    }
    Ok(dir)
}

/// Copies the contributor `contributor`, which has a Rust entry, below
/// `contrib/<ID>/` of its host `host` staged in `target`, renames its crate
/// root to [`contributed_root`] and judges the glue of the object its crate
/// stands for, as [`stage_copy`] judges a feature's.
fn stage_rust_contributor(
    view: &StagedView,
    host: &FeatureSpec,
    contributor: &FeatureSpec,
    target: &Path,
    pins: &Pins,
) -> Result<StagedContributor> {
    let id = &contributor.name;
    let dir = contributor_dir(host, contributor, target)?;
    vendor::copy_tree_except(&view.join(id), &dir, NOT_COPIED)?;
    stage_external_imports(&view.join(id), &dir)?;
    let root = contributed_root(id);
    let staged = dir.join(&root);
    if staged.symlink_metadata().is_ok() {
        bail!("feature {id}: {root}, the staged name of the Rust root {RUST_ROOT}, already exists");
    }
    fs::rename(dir.join(RUST_ROOT), &staged).with_context(|| {
        format!("cannot stage the Rust root {RUST_ROOT} of feature {id} as {root}")
    })?;
    let renames = [(RUST_ROOT.to_string(), root.clone())];
    let written = &contributor.v2.build;
    let mut object = written
        .contributed_object(id)
        .expect("filtered: the contributor has a Rust entry");
    object.sources = vec![root];
    let build = BuildSpec {
        flags: Flags {
            include_dirs: written.flags.include_dirs.clone(),
            local_include_dirs: written.flags.local_include_dirs.clone(),
            cflags: written.flags.cflags.clone(),
            ..Flags::default()
        },
        object: vec![toml::Spanned::new(0..0, object)],
        ffi_dirs: written.ffi_dirs.clone(),
        links: written.links.clone(),
        ctypes_prefix: written.ctypes_prefix.clone(),
        ..BuildSpec::default()
    };
    let mut judged = (*contributor.v2).clone();
    judged.build = build.clone();
    judged.contributors.clear();
    let exports =
        crate::kmi::export_gate::judge(&dir, &view.join(id), &judged, pins.feature(id), &renames)?;
    let request = FeatureRequest {
        objects: build
            .object
            .iter()
            .map(|object| GenerateObject {
                name: object.get_ref().name.clone(),
                sources: object.get_ref().sources.clone(),
            })
            .collect(),
        native: exports.native,
        glue: exports.glue,
        helper_header: exports.helper_header,
        traces: Vec::new(),
    };
    Ok(StagedContributor {
        id: id.clone(),
        dir,
        build,
        v2: (*contributor.v2).clone(),
        request,
    })
}

/// Where the answers of one staged feature are among the units of
/// [`feature_units`]: its own unit and those of its Rust contributors, in
/// their order, each `None` when it generates nothing.
struct UnitIndex {
    feature: Option<usize>,
    contributors: Vec<Option<usize>>,
}

impl UnitIndex {
    /// The answers of the feature and of its Rust contributors.
    fn answers<'a>(
        &self,
        answers: &'a [GenerateUnitResult],
    ) -> (
        Option<&'a GenerateUnitResult>,
        Vec<Option<&'a GenerateUnitResult>>,
    ) {
        (
            self.feature.map(|i| &answers[i]),
            self.contributors
                .iter()
                .map(|unit| unit.map(|i| &answers[i]))
                .collect(),
        )
    }
}

/// The units of the features of `staged` and of their Rust contributors
/// that generate something, and for each feature where its answers are.
fn feature_units<'s>(staged: &'s [Staged<'_>]) -> (Vec<FeatureUnit<'s>>, Vec<UnitIndex>) {
    let mut units = Vec::new();
    let mut index = Vec::new();
    let mut push = |unit: FeatureUnit<'s>| {
        if generate::is_empty(&unit.request) {
            return None;
        }
        units.push(unit);
        Some(units.len() - 1)
    };
    for feature in staged {
        let own = push(FeatureUnit {
            id: &feature.spec.name,
            dir: &feature.target,
            spec: &feature.generated.build,
            request: feature.request.clone(),
        });
        let contributors = feature
            .rust_contributors
            .iter()
            .map(|contributor| {
                push(FeatureUnit {
                    id: &contributor.id,
                    dir: &contributor.dir,
                    spec: &contributor.build,
                    request: contributor.request.clone(),
                })
            })
            .collect();
        index.push(UnitIndex {
            feature: own,
            contributors,
        });
    }
    (units, index)
}

/// Writes the checked answers `answers` of the plugin into the staged
/// feature `staged` and its Rust contributors, then copies the files of the
/// other `contributors` below `contrib/<id>/` and writes the Kbuild and
/// the other files of its definition (`module`: the module form, which has
/// no Kconfig); the contributors' entries go into the Kbuild. Returns the
/// members that the feature's own answer added; a Rust contributor's
/// answer is its own unit's.
fn stage_finish(
    view: &StagedView,
    staged: Staged<'_>,
    answers: (
        Option<&GenerateUnitResult>,
        Vec<Option<&GenerateUnitResult>>,
    ),
    module: Option<&Macros>,
    contributors: &[&FeatureSpec],
) -> Result<generate::Members> {
    let Staged {
        spec,
        target,
        mut generated,
        rust_contributors,
        ..
    } = staged;
    let (answer, contributor_answers) = answers;
    let target = target.as_path();
    let members = match answer {
        Some(answer) => generate::write_feature(target, &mut generated.build, answer)?,
        None => generate::Members::new(),
    };
    let mut rust: BTreeMap<String, V2Feature> = BTreeMap::new();
    for (mut contributor, answer) in rust_contributors.into_iter().zip(contributor_answers) {
        if let Some(answer) = answer {
            generate::write_feature(&contributor.dir, &mut contributor.build, answer)?;
        }
        let build = &mut contributor.v2.build;
        let entry = build
            .contributed_rust_mut()
            .expect("staged: the contributor has a Rust entry");
        entry.sources = contributor
            .build
            .object
            .pop()
            .expect("the unit has the one object of the crate")
            .into_inner()
            .sources;
        for include in contributor.build.flags.local_include_dirs {
            if !build.flags.local_include_dirs.contains(&include) {
                build.flags.local_include_dirs.push(include);
            }
        }
        rust.insert(contributor.id, contributor.v2);
    }
    for contributor in contributors {
        if let Some(v2) = rust.remove(&contributor.name) {
            generated.contributors.push(Arc::new(v2));
            continue;
        }
        let dir = contributor_dir(spec, contributor, target)?;
        vendor::copy_tree_except(&view.join(&contributor.name), &dir, NOT_COPIED)?;
        stage_external_imports(&view.join(&contributor.name), &dir)?;
        generated.contributors.push(contributor.v2.clone());
    }
    let v2 = &generated;
    let macros = match module {
        Some(macros) => macros.ccflags_for(MacroUses::scan(target)?),
        None => String::new(),
    };
    let files = v2.files(module.is_some(), &macros).map_err(|err| {
        anyhow::anyhow!("feature {}: cannot generate its files: {err}", spec.name)
    })?;
    for (name, text) in files {
        fs::write(target.join(&name), text)
            .with_context(|| format!("cannot write {name} of feature {}", spec.name))?;
    }
    // The modinfo block goes at the end of the staged copy only; the vendor
    // source is never written.
    let appends = v2.modinfo_appends().map_err(|err| {
        anyhow::anyhow!("feature {}: cannot generate its files: {err}", spec.name)
    })?;
    for (name, block) in appends {
        let path = target.join(&name);
        let mut text = fs::read_to_string(&path).with_context(|| {
            format!(
                "cannot read {name} of feature {} to append its modinfo",
                spec.name
            )
        })?;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&block);
        fs::write(&path, text).with_context(|| {
            format!(
                "cannot append the modinfo to {name} of feature {}",
                spec.name
            )
        })?;
    }
    Ok(members)
}

/// Copies [`EXTERNAL_IMPORTS`] of the v2 feature in `source`, if it has one,
/// to the same place below `target`: the module build reads it there as
/// `KBUILD_EXTRA_SYMBOLS`. The other ABI baselines are not staged.
fn stage_external_imports(source: &Path, target: &Path) -> Result<()> {
    let from = source.join(EXTERNAL_IMPORTS);
    if !from.is_file() {
        return Ok(());
    }
    let to = target.join(EXTERNAL_IMPORTS);
    fs::create_dir_all(to.parent().expect("a file in abi/"))
        .with_context(|| format!("cannot create {}", target.join(ABI_DIR).display()))?;
    fs::copy(&from, &to).with_context(|| format!("cannot stage {}", from.display()))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PlannedFeature {
    /// With the option values of the layers laid over its `[preset]`.
    pub spec: FeatureSpec,
    pub mode: FeatureMode,
    /// Whether a layer writes option values of the feature.
    pub layer_config: bool,
}

/// The option values the board layers and the profile write for each
/// feature (its features table entry's `config`), by feature ID, merged in
/// layer order.
pub type LayerConfig = BTreeMap<String, Vec<Setting>>;

/// Lays the option values of the layers over the `[preset]` of a feature:
/// a key the preset writes keeps its place and takes the layer's value, a new
/// key follows the preset in layer order. An unknown option or a value that
/// does not fit the option's type is a problem of `label`.
fn overlay_preset(
    spec: &FeatureSpec,
    settings: &[Setting],
    label: &str,
    problems: &mut Vec<String>,
) -> Option<FeatureSpec> {
    let v2 = &spec.v2;
    let mut overlaid = V2Feature::clone(v2);
    let mut next = overlaid
        .manifest
        .preset
        .values()
        .map(|value| value.span().end)
        .max()
        .unwrap_or(0);
    let before = problems.len();
    for setting in settings {
        let key = &setting.key;
        let Some(option) = v2.options.get(key) else {
            let keys: Vec<&str> = v2.options.list.iter().map(|o| o.key.as_str()).collect();
            problems.push(format!(
                "{label}: config.{key}: the feature has no option {key} (options: {})",
                if keys.is_empty() {
                    "none".to_string()
                } else {
                    keys.join(", ")
                }
            ));
            continue;
        };
        if let Err(message) = crate::build::manifest::check::value_fits(option, &setting.value) {
            problems.push(format!("{label}: config.{key}: {message}"));
            continue;
        }
        if matches!(&setting.value, toml::Value::String(text) if crate::build::manifest::check::has_newline(text))
        {
            problems.push(format!(
                "{label}: config.{key}: the value must be one line (it becomes a config line)"
            ));
            continue;
        }
        let span = match overlaid.manifest.preset.get(key) {
            Some(value) => value.span(),
            None => {
                next += 1;
                next..next
            }
        };
        overlaid
            .manifest
            .preset
            .insert(key.clone(), toml::Spanned::new(span, setting.value.clone()));
    }
    if problems.len() > before {
        return None;
    }
    Some(FeatureSpec {
        v2: Arc::new(overlaid),
        ..spec.clone()
    })
}

pub fn plan(
    refs: &[FeatureRef],
    specs: &BTreeMap<String, FeatureSpec>,
    source: &Source,
    profile: &str,
) -> Result<Vec<PlannedFeature>, ConfigError> {
    plan_with_config(
        refs,
        specs,
        source,
        profile,
        &[],
        &[],
        PlanLayers {
            relations: &[],
            config: &LayerConfig::new(),
        },
    )
}

/// What the board layers and the profile add to the plan beyond the
/// features: their relations and their option values.
#[derive(Clone, Copy)]
pub(crate) struct PlanLayers<'a> {
    pub relations: &'a [crate::config::device::ResolvedRelations],
    pub config: &'a LayerConfig,
}

/// Plans with final unsafe and device/profile requests available for ordering.
pub(crate) fn plan_with_config(
    refs: &[FeatureRef],
    specs: &BTreeMap<String, FeatureSpec>,
    source: &Source,
    profile: &str,
    extra_config: &[String],
    profile_config: &[Fragment],
    layers: PlanLayers<'_>,
) -> Result<Vec<PlannedFeature>, ConfigError> {
    let mut problems = Vec::new();
    let mut planned: Vec<PlannedFeature> = Vec::new();
    for (index, feature) in refs.iter().enumerate() {
        let label = format!("profile {profile}: feature {}", feature.name);
        if refs[..index].iter().any(|other| other.name == feature.name) {
            problems.push(format!("{label} is listed more than once"));
            continue;
        }
        let Some(spec) = specs.get(&feature.name) else {
            problems.push(format!("{label} does not exist in the vendor source"));
            continue;
        };
        let settings = layers
            .config
            .get(&feature.name)
            .filter(|settings| !settings.is_empty());
        let overlaid = match settings {
            Some(settings) => match overlay_preset(spec, settings, &label, &mut problems) {
                Some(overlaid) => overlaid,
                None => continue,
            },
            None => spec.clone(),
        };
        let spec = &overlaid;
        if !spec.supports(feature.mode) {
            problems.push(format!(
                "{label} does not support mode {} (supported: {})",
                feature.mode,
                spec.modes
                    .iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if feature.mode == FeatureMode::Builtin {
            let v2 = &spec.v2;
            let own_enable = v2.options.get("enable");
            let preset = v2.manifest.preset.get("enable");
            if own_enable.is_some_and(|o| {
                o.spec.kind == crate::build::manifest::options::OptionType::Tristate
            }) && preset.is_some_and(|v| v.get_ref().as_str() == Some("m"))
            {
                problems.push(format!(
                    "{}: {label} resolves builtin but its own tristate enable preset is m; use true (module_args selects m for module mode)",
                    crate::build::problem::codes::E_BUILTIN_TRISTATE_M
                ));
            }
        }
        if !spec.matches_branch(&source.kmi.branch) {
            problems.push(format!(
                "{label} does not support KMI branch {} (supported: {})",
                source.kmi.branch,
                spec.branches.join(", ")
            ));
        }
        planned.push(PlannedFeature {
            spec: overlaid.clone(),
            mode: feature.mode,
            layer_config: settings.is_some(),
        });
    }
    let mut targets: BTreeMap<&str, &str> = BTreeMap::new();
    for feature in &planned {
        for tree_path in feature.spec.headers.keys() {
            if let Some(other) = targets.insert(tree_path, &feature.spec.name) {
                problems.push(format!(
                    "profile {profile}: features {other} and {} both install {tree_path}",
                    feature.spec.name
                ));
            }
        }
    }
    if problems.is_empty() {
        order_settled(planned, extra_config, profile_config, layers.relations)
    } else {
        Err(ConfigError::many(problems))
    }
}

/// Orders features until the order and the activity it implies agree. Feature
/// presets later in the fragment override earlier ones, so a reorder can change
/// which features are active and hence which `optional` and layer edges apply.
/// The sort is stable, so an already settled order is a fixed point.
fn order_settled(
    mut planned: Vec<PlannedFeature>,
    extra_config: &[String],
    profile_config: &[Fragment],
    layer_relations: &[crate::config::device::ResolvedRelations],
) -> Result<Vec<PlannedFeature>, ConfigError> {
    let names = |p: &[PlannedFeature]| p.iter().map(|f| f.spec.name.clone()).collect::<Vec<_>>();
    for _ in 0..=planned.len() + 1 {
        let requested = config_requests(&planned, extra_config, profile_config);
        let sorted = crate::build::relations::order(planned.clone(), &requested, layer_relations)?;
        if names(&sorted) == names(&planned) {
            return Ok(sorted);
        }
        planned = sorted;
    }
    Err(ConfigError::new(
        crate::build::problem::Problem::new(
            crate::build::problem::codes::E_REL,
            None,
            "profile",
            format!(
                "feature order does not settle: presets that override another feature's enable change which relations apply; order: {}",
                names(&planned).join(", ")
            ),
        )
        .to_string(),
    )
    .with_hint("remove preset overrides that change feature activity when the order changes"))
}

pub fn module_features(planned: &[PlannedFeature]) -> Vec<&PlannedFeature> {
    planned
        .iter()
        .filter(|f| f.mode == FeatureMode::Module)
        .collect()
}

/// The `lunar-features` fragment: the config lines of the builtin features in
/// plan order, then `extra`. A module of a `module_kconfig` feature whose
/// options a layer writes adds its lines too (a tristate `"y"` as `m`): its
/// options are in the kernel's Kconfig, and what they select there must be
/// built in. Without layer values the module form only gets its `make`
/// arguments, as before.
pub fn config_fragment(planned: &[PlannedFeature], extra: &[String]) -> Option<Fragment> {
    let lines: Vec<(String, String)> = planned
        .iter()
        .flat_map(|f| {
            let origin = format!("feature {}", f.spec.name);
            fragment_lines(f)
                .into_iter()
                .map(move |line| (line, origin.clone()))
        })
        .chain(
            extra
                .iter()
                .map(|line| (line.clone(), "the build".to_string())),
        )
        .collect();
    let text: String = lines.iter().map(|(line, _)| format!("{line}\n")).collect();
    let origins = lines
        .into_iter()
        .filter_map(|(line, origin)| {
            crate::build::kconfig::parse_line(&line).map(|r| (r.symbol, origin))
        })
        .collect();
    (!text.is_empty()).then(|| Fragment {
        name: FEATURES_FRAGMENT.to_string(),
        text,
        origins,
    })
}

/// Uses the same fragment precedence as final build configuration assertions.
pub(crate) fn config_requests(
    planned: &[PlannedFeature],
    extra: &[String],
    profile_config: &[Fragment],
) -> Vec<crate::build::kconfig::Requested> {
    config_fragment(planned, extra)
        .iter()
        .chain(profile_config)
        .flat_map(|f| crate::build::kconfig::parse_fragment(&f.text))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Macros {
    pub android_version: u32,
    pub kmi_generation: u32,
    pub ogki: bool,
    pub source_id: String,
    pub product_version: String,
}

impl Macros {
    pub fn new(
        source: &Source,
        flavor: Flavor,
        tree_generation: Option<u32>,
        product_version: &str,
    ) -> Result<Self, ConfigError> {
        let android = source
            .kmi
            .android_release()
            .and_then(|release| release.strip_prefix("android"))
            .and_then(|digits| digits.parse::<u32>().ok())
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "kmi.branch {:?} of source {} has no androidNN prefix",
                    source.kmi.branch, source.id
                ))
                .with_hint("set kmi.branch to a branch with an androidNN prefix")
            })?;
        let generation = match source.kmi.generation {
            Generation::Value(n) => n,
            Generation::Tree => tree_generation.ok_or_else(|| {
                ConfigError::new(format!(
                    "kmi.generation of source {} is \"tree\" and no cached value exists; run `lunar sources check {}` first",
                    source.id, source.id
                ))
                .with_hint("run the source check to cache the tree generation")
            })?,
        };
        let literal = |value: &str| {
            !value.is_empty()
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        };
        for (what, value) in [
            ("source id", source.id.as_str()),
            ("product version", product_version),
        ] {
            if !literal(value) {
                return Err(ConfigError::new(format!(
                    "{what} {value:?} cannot be passed to the compiler as a string literal"
                )));
            }
        }
        Ok(Self {
            android_version: android,
            kmi_generation: generation,
            ogki: flavor == Flavor::Ogki,
            source_id: source.id.clone(),
            product_version: product_version.to_string(),
        })
    }

    /// The macros every feature gets. The product version flag goes only to
    /// features that name it, preserving other ccache entries.
    pub fn ccflags(&self) -> String {
        format!(
            "-DLUNAR_ANDROID_VERSION={} -DLUNAR_KMI_GENERATION={} -DLUNAR_OGKI={} -DLUNAR_SOURCE_ID=\\\"{}\\\"",
            self.android_version,
            self.kmi_generation,
            u8::from(self.ogki),
            self.source_id,
        )
    }

    fn feature_flags(&self, used: MacroUses) -> impl Iterator<Item = String> + '_ {
        [(used.version, VERSION_MACRO, self.product_version.as_str())]
            .into_iter()
            .filter(|(used, _, _)| *used)
            .map(|(_, name, value)| format!("-D{name}=\\\"{value}\\\""))
    }

    fn ccflags_for(&self, used: MacroUses) -> String {
        let mut flags = self.ccflags();
        for flag in self.feature_flags(used) {
            flags.push(' ');
            flags.push_str(&flag);
        }
        flags
    }
}

pub const VERSION_MACRO: &str = "LUNAR_PRODUCT_VERSION";

#[derive(Debug, Default, PartialEq, Eq)]
struct MacroUses {
    version: bool,
}

impl MacroUses {
    fn scan(dir: &Path) -> Result<Self> {
        let mut used = Self::default();
        used.scan_dir(dir)?;
        Ok(used)
    }

    fn scan_dir(&mut self, dir: &Path) -> Result<()> {
        let entries =
            fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                self.scan_dir(&path)?;
            } else if kind.is_file() {
                let bytes =
                    fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
                let mentions = |name: &str| {
                    bytes
                        .windows(name.len())
                        .any(|part| part == name.as_bytes())
                };
                self.version = self.version || mentions(VERSION_MACRO);
            }
            if self.version {
                break;
            }
        }
        Ok(())
    }
}

/// Gives the builtin feature staged in `dir` the macros its files name, in the
/// kbuild file kbuild reads there (`Kbuild` before `Makefile`), for its
/// directory and those below it.
fn add_feature_flags(dir: &Path, macros: &Macros) -> Result<()> {
    let used = MacroUses::scan(dir)?;
    if used == MacroUses::default() {
        return Ok(());
    }
    let file = if dir.join("Kbuild").is_file() {
        dir.join("Kbuild")
    } else {
        dir.join("Makefile")
    };
    let mut text =
        fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for flag in macros.feature_flags(used) {
        text.push_str(&format!("subdir-ccflags-y += {flag}\n"));
    }
    fs::write(&file, text).with_context(|| format!("cannot write {}", file.display()))
}

/// The directory under `lunar/` in the kernel tree (and under the module
/// staging directory) that holds the copy of feature `id`: the ID itself
/// (`lunar/core/info/`). Every path that places a feature in the kernel
/// build goes through this function, so the staged layout can change in one
/// place. kbuild descends several directory levels from one `obj-y +=
/// core/info/` entry (the kernel's own drivers/Makefile does it, e.g.
/// `obj-y += char/ipmi/`), so no intermediate Kbuild files are needed.
pub fn tree_dir(id: &str) -> &str {
    id
}

/// `id` as one file name component (log and tag names): `/` becomes `-`.
pub fn flat_name(id: &str) -> String {
    id.replace('/', "-")
}

/// The menus of the generated `lunar/Kconfig`: the main one, titled with
/// the `name` of lunar's root vendor, and one submenu inside it for each
/// other repository with features, in lunar.toml order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Menu {
    pub title: String,
    pub subs: Vec<SubMenu>,
}

/// The submenu of a repository other than lunar's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubMenu {
    /// The repository's root namespace: the first name of the directories
    /// it holds below `lunar/`.
    pub namespace: String,
    /// The `name` of its root vendor.
    pub title: String,
}

impl Menu {
    /// The main menu titled `title`, without submenus.
    pub fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            subs: Vec::new(),
        }
    }

    /// The submenu of the feature `id`: the one whose namespace is its
    /// first name; `None` for the main menu.
    fn sub_of(&self, id: &str) -> Option<usize> {
        let first = id.split('/').next();
        self.subs
            .iter()
            .position(|sub| first == Some(sub.namespace.as_str()))
    }
}

/// `title` as a quoted Kconfig prompt.
fn quoted(title: &str) -> String {
    let title = title.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{title}\"")
}

/// `lunar/Kconfig`: the menu `menu`, sourcing the `Kconfig` of each
/// feature directory of `dirs` (relative to `lunar/`: a feature's
/// [`tree_dir`], which is its ID); see [`generate_kconfig_of`].
pub fn generate_kconfig(menu: &Menu, dirs: &[&str]) -> String {
    let sources: Vec<(&str, &str)> = dirs.iter().map(|dir| (*dir, *dir)).collect();
    generate_kconfig_of(menu, &sources)
}

/// `lunar/Kconfig`: the menu `menu`, sourcing the `Kconfig` of each
/// directory of `sources` (relative to `lunar/`: a feature's
/// [`tree_dir`], or the `contrib/<id>` directory of a contributor below
/// its host's), each beside the ID of the feature it belongs to. The
/// directories of the features of another repository go to its submenu,
/// which comes only with at least one of them; a contributor goes by its
/// own repository, not by its host's.
pub fn generate_kconfig_of(menu: &Menu, sources: &[(&str, &str)]) -> String {
    let source = |dir: &str| format!("source \"{LUNAR_DIR}/{dir}/Kconfig\"\n");
    let mut text = format!("{GENERATED}\nmenu {}\n\n", quoted(&menu.title));
    for (dir, _) in sources.iter().filter(|(_, id)| menu.sub_of(id).is_none()) {
        text.push_str(&source(dir));
    }
    for (i, sub) in menu.subs.iter().enumerate() {
        let mut inside = sources
            .iter()
            .filter(|(_, id)| menu.sub_of(id) == Some(i))
            .peekable();
        if inside.peek().is_none() {
            continue;
        }
        text.push_str(&format!("\nmenu {}\n\n", quoted(&sub.title)));
        for (dir, _) in inside {
            text.push_str(&source(dir));
        }
        text.push_str("\nendmenu\n");
    }
    text.push_str("\nendmenu\n");
    text
}

pub fn generate_makefile(builtin: &[&str], macros: &Macros) -> String {
    let mut text = format!("{GENERATED}\nsubdir-ccflags-y += {}\n\n", macros.ccflags());
    for name in builtin {
        text.push_str(&format!("obj-y += {}/\n", tree_dir(name)));
    }
    text
}

/// The lines a planned feature adds to the `lunar-features` fragment.
pub fn fragment_lines(feature: &PlannedFeature) -> Vec<String> {
    match feature.mode {
        FeatureMode::Builtin => feature.spec.config_lines(),
        FeatureMode::Module => module_kconfig_lines(feature),
    }
}

/// The [`fragment_lines`] of `feature`, each with the `[preset]` key (an
/// option or a kernel symbol) that writes it.
pub fn fragment_entries(feature: &PlannedFeature) -> Vec<(String, String)> {
    let v2 = &feature.spec.v2;
    // Rendered once in `load_specs`, which rejects a failure.
    match feature.mode {
        FeatureMode::Builtin => v2.preset_entries(false).unwrap_or_default(),
        FeatureMode::Module
            if feature.layer_config && v2.build.flags.module_kconfig && v2.host().is_none() =>
        {
            v2.preset_entries(true).unwrap_or_default()
        }
        FeatureMode::Module => Vec::new(),
    }
}

fn module_kconfig_lines(feature: &PlannedFeature) -> Vec<String> {
    let v2 = &feature.spec.v2;
    if feature.layer_config && v2.build.flags.module_kconfig && v2.host().is_none() {
        // Rendered once in `load_specs`, which rejects a failure.
        v2.module_fragment_lines().unwrap_or_default()
    } else {
        Vec::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSource {
    pub name: String,
    pub dir: PathBuf,
    pub config: Vec<String>,
    pub external_imports: Vec<PathBuf>,
    /// The `Module.symvers` of the stock providers that only the stock
    /// module set gives, written into `dir` by the build before `make`;
    /// relative to `dir`.
    pub stock_symvers: Vec<PathBuf>,
    /// The members that generate added to the module's feature.
    pub members: generate::Members,
}

/// The `make` arguments of a feature built as a module: the `[preset]`
/// values of its own options.
pub fn module_config_args(spec: &FeatureSpec) -> Vec<String> {
    // Rendered once in `load_specs`, which rejects a failure.
    spec.v2.module_args().unwrap_or_default()
}

/// The `make` arguments a contributor adds to its host's module: its own,
/// and, while its enable is on, the host options its enable selects (the
/// module form runs no Kconfig to apply `select`).
fn contributor_module_args(host: &V2Feature, contributor: &FeatureSpec) -> Vec<String> {
    let mut args = module_config_args(contributor);
    let v2 = &contributor.v2;
    let on = v2.options.get("enable").is_some_and(|enable| {
        let prefix = format!("CONFIG_{}=", enable.symbol);
        args.iter().any(|arg| arg.starts_with(&prefix))
    });
    if on {
        for option in host.selected_by(v2) {
            let symbol = &option.symbol;
            let value = match option.spec.kind {
                OptionType::Bool => "y",
                OptionType::Tristate => "m",
                _ => continue,
            };
            let arg = format!("CONFIG_{symbol}={value}");
            if !args.contains(&arg) {
                args.push(arg);
            }
        }
    }
    args
}

/// Stages the module features of `planned` below `mod_dir`, each in its
/// own directory: every one copied and judged first, then one generate
/// call for all of them ([`generate`]), then the answers written and the
/// rest of each staging done.
pub fn stage_modules(
    mod_dir: &Path,
    view: &StagedView,
    planned: &[PlannedFeature],
    macros: &Macros,
    pins: &Pins,
    generator: &Generator<'_>,
) -> Result<Vec<ModuleSource>> {
    check_hosts(planned, FeatureMode::Module)?;
    let mut staged = Vec::new();
    for feature in module_features(planned) {
        let name = &feature.spec.name;
        if feature.spec.host().is_some() {
            // Built into its host's module.
            continue;
        }
        let target = mod_dir.join(tree_dir(name));
        if target.symlink_metadata().is_ok() {
            bail!("{} already exists", target.display());
        }
        let contributors = contributors_of(planned, name, FeatureMode::Module);
        staged.push(stage_copy(
            view,
            &feature.spec,
            &target,
            pins,
            generator,
            &contributors,
        )?);
    }
    let (units, index) = feature_units(&staged);
    let answers = generate::generate(generator, GenerateMode::Module, &units, None)?;
    drop(units);
    let mut sources = Vec::new();
    for (feature, unit) in staged.into_iter().zip(index) {
        let spec = feature.spec;
        let name = &spec.name;
        let target = feature.target.clone();
        let v2 = &spec.v2;
        let contributors = contributors_of(planned, name, FeatureMode::Module);
        let members = stage_finish(
            view,
            feature,
            unit.answers(&answers.features),
            Some(macros),
            &contributors,
        )?;
        let mut config = module_config_args(spec);
        for contributor in &contributors {
            config.extend(contributor_module_args(v2, contributor));
        }
        let external_imports = std::iter::once(PathBuf::from(EXTERNAL_IMPORTS))
            .chain(contributors.iter().map(|contributor| {
                PathBuf::from(contrib_dir(&contributor.name)).join(EXTERNAL_IMPORTS)
            }))
            .filter(|path| target.join(path).is_file())
            .collect();
        sources.push(ModuleSource {
            name: name.clone(),
            dir: target,
            config,
            external_imports,
            stock_symvers: Vec::new(),
            members,
        });
    }
    Ok(sources)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "file", content = "line", rename_all = "lowercase")]
pub enum HookPoint {
    Kbuild(usize),
    Makefile(usize),
}

#[derive(Debug, Clone)]
pub struct TopLevel {
    pub kbuild: Option<String>,
    pub makefile: String,
    pub kconfig: String,
}

#[derive(Debug, Clone)]
pub struct HookedTop {
    pub kbuild: Option<String>,
    pub makefile: String,
    pub kconfig: String,
    pub point: HookPoint,
}

const KBUILD_LINE: &str = "obj-y\t\t\t+= lunar/";
const MAKEFILE_LINE: &str = "core-y\t\t+= lunar/";
const KCONFIG_LINE: &str = "source \"lunar/Kconfig\"";

fn words(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

fn with_final_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

pub fn hook_top_level(top: &TopLevel) -> Result<HookedTop> {
    let kconfig = format!(
        "{}\n{KCONFIG_LINE}\n",
        with_final_newline(&top.kconfig).trim_end()
    );
    if let Some(kbuild) = &top.kbuild
        && kbuild
            .lines()
            .any(|line| words(line) == ["obj-y", "+=", "kernel/"])
    {
        let text = format!("{}{KBUILD_LINE}\n", with_final_newline(kbuild));
        let line = text.lines().count();
        return Ok(HookedTop {
            kbuild: Some(text),
            makefile: top.makefile.clone(),
            kconfig,
            point: HookPoint::Kbuild(line),
        });
    }
    let lines: Vec<&str> = top.makefile.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let start = index;
        while index + 1 < lines.len() && lines[index].trim_end().ends_with('\\') {
            index += 1;
        }
        let end = index;
        index += 1;
        let first = words(lines[start]);
        let is_core_kernel = first.first() == Some(&"core-y")
            && first.get(1) == Some(&"+=")
            && lines[start..=end]
                .iter()
                .flat_map(|line| words(line))
                .any(|word| word == "kernel/");
        if is_core_kernel {
            let mut out: Vec<&str> = lines[..=end].to_vec();
            out.push(MAKEFILE_LINE);
            out.extend_from_slice(&lines[end + 1..]);
            return Ok(HookedTop {
                kbuild: top.kbuild.clone(),
                makefile: format!("{}\n", out.join("\n")),
                kconfig,
                point: HookPoint::Makefile(end + 2),
            });
        }
    }
    bail!(
        "cannot find where to add lunar/ to the build: the top-level Kbuild has no \"obj-y += kernel/\" line and the top-level Makefile has no \"core-y += kernel/ ...\" line"
    )
}

/// The extension area layout of a plan with the `ext_feature` of the Rust
/// runtime `runtime`; `None` without it or without a runtime. Every
/// planned v2 feature with `[ext]` takes part, active or not, so that the
/// layout does not depend on configuration values.
pub fn ext_layout(
    planned: &[PlannedFeature],
    runtime: Option<&Runtime>,
) -> Result<Option<ext::Layout>> {
    let Some(runtime) = runtime else {
        return Ok(None);
    };
    if !planned
        .iter()
        .any(|f| f.spec.name == runtime.declared.ext_feature)
    {
        return Ok(None);
    }
    let mut declarers = Vec::new();
    for feature in planned {
        let v2 = &feature.spec.v2;
        let Some(parsed) = v2.manifest.ext() else {
            continue;
        };
        let declared = parsed.map_err(|problems| {
            anyhow::anyhow!(
                "feature {}: invalid [ext]: {}",
                feature.spec.name,
                problems.join("; ")
            )
        })?;
        let modules = if feature.mode == FeatureMode::Module {
            let mut names: Vec<String> = Vec::new();
            for object in &v2.build.object {
                let name = &object.get_ref().name;
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            names
        } else {
            Vec::new()
        };
        declarers.push(ext::Declarer {
            id: feature.spec.name.clone(),
            mode: feature.mode,
            ext: declared,
            modules,
            enable: v2.options.get("enable").map(|enable| enable.symbol.clone()),
        });
    }
    ext::Layout::new(&declarers)
        .map(Some)
        .map_err(anyhow::Error::msg)
}

#[derive(Debug, Clone, Serialize)]
pub struct IntegrationRecord {
    pub features: Vec<String>,
    pub headers: Vec<String>,
    pub hook: Option<HookPoint>,
    /// The members that generate added to each builtin feature, by
    /// feature, for the inspect stage; not recorded.
    #[serde(skip)]
    pub members: BTreeMap<String, generate::Members>,
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub(super) fn header_targets(manifest: &Manifest) -> impl Iterator<Item = &String> {
    manifest
        .relations
        .optional
        .iter()
        .chain(&manifest.relations.after)
}

/// Checks that every header of feature `id` (tree path to feature path) has
/// relative paths.
fn checked_headers(
    id: &str,
    headers: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    for (tree_path, source) in &headers {
        if !is_relative_path(tree_path) || !is_relative_path(source) {
            return Err(ConfigError::new(format!(
                "{id}/{MANIFEST_FILE}: integrate.headers entry {tree_path:?} = {source:?} needs relative paths inside the kernel tree and feature directory"
            ))
            .with_at(location(format!("{id}/{MANIFEST_FILE}"), None, Some("integrate.headers")))
            .with_hint("use relative paths within the kernel tree and feature directory"));
        }
    }
    Ok(headers)
}

/// The headers that feature `id` installs, derived from the files of its
/// directory `dir` (a staged copy holds the header sources, manifest.toml
/// and build.toml that [`header_exports`] lists) and its vendor `vendor_id`.
fn installed_headers(
    dir: &Path,
    id: &str,
    vendor_id: &str,
) -> Result<Option<BTreeMap<String, String>>, ConfigError> {
    let Some(text) = read_optional(&dir.join(MANIFEST_FILE)).map_err(|err| {
        ConfigError::new(format!("{err:#}")).with_at(location(
            format!("{id}/{MANIFEST_FILE}"),
            None,
            None,
        ))
    })?
    else {
        return Ok(None);
    };
    let build = read_optional(&dir.join(BUILD_FILE)).map_err(|err| {
        ConfigError::new(format!("{err:#}")).with_at(location(
            format!("{id}/{BUILD_FILE}"),
            None,
            None,
        ))
    })?;
    let mut paths = Vec::new();
    crate::build::manifest::walk_files(dir, "", &mut paths).map_err(|err| {
        ConfigError::new(format!("{err:#}")).with_at(location(id.to_string(), None, None))
    })?;
    paths.sort();
    let headers = crate::build::manifest::layout::installed_headers(
        id,
        &paths,
        vendor_id,
        &text,
        build.as_deref(),
    )
    .map_err(|err| {
        ConfigError::new(format!("{id}/{MANIFEST_FILE}: {err}"))
            .with_at(location(format!("{id}/{MANIFEST_FILE}"), None, None))
            .with_hint("fix the feature manifest syntax and fields")
    })?;
    checked_headers(id, headers).map(Some)
}

/// The files of `feature` (of `vendor`) that installing its headers reads:
/// the header sources, its manifest.toml and build.toml; empty when it
/// installs none.
pub(super) fn header_exports(
    feature: &IndexedFeature,
    vendor: crate::build::manifest::VendorOf<'_>,
) -> Result<Vec<String>, ConfigError> {
    let headers = header_installs(feature, vendor)?;
    let mut paths = BTreeSet::new();
    for source in headers.values() {
        if !feature.paths.contains(source) {
            return Err(ConfigError::new(format!(
                "{}: header source {source} does not exist in the feature",
                feature.file(MANIFEST_FILE)
            ))
            .with_at(location(
                feature.file(MANIFEST_FILE),
                None,
                Some("integrate.headers"),
            ))
            .with_hint("add the header source to the feature or correct its path"));
        }
        paths.insert(feature.file(source));
    }
    if !paths.is_empty() {
        paths.insert(feature.file(MANIFEST_FILE));
        if feature.texts.contains_key(BUILD_FILE) {
            paths.insert(feature.file(BUILD_FILE));
        }
    }
    Ok(paths.into_iter().collect())
}

/// The headers that feature `feature` of vendor `vendor` installs, written
/// or derived: tree path to feature path; none without a manifest.
fn header_installs(
    feature: &IndexedFeature,
    vendor: crate::build::manifest::VendorOf<'_>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    if !feature.texts.contains_key(MANIFEST_FILE) {
        return Ok(BTreeMap::new());
    }
    let parsed = crate::build::manifest::parse(feature, vendor, &mut Vec::new())
        .map_err(|err| ConfigError::new(format!("{err:#}")))?;
    let Some(manifest) = parsed.manifest else {
        return Err(ConfigError::new(format!(
            "{}: the manifest does not parse",
            feature.file(MANIFEST_FILE)
        ))
        .with_at(location(feature.file(MANIFEST_FILE), None, None))
        .with_hint("fix the feature manifest syntax and fields"));
    };
    checked_headers(&feature.id, manifest.integrate.headers)
}

/// The problems of the headers that the unselected header targets
/// `targets` of `index` install ([`integrate`]): in a project of several
/// repositories with features, each lies in the include directory of its
/// repository ([`crate::build::index::VendorIndex::header_problems`]).
pub(super) fn target_header_problems(
    index: &crate::build::index::VendorIndex,
    targets: &BTreeSet<String>,
) -> Result<Vec<crate::build::problem::Problem>, ConfigError> {
    if index.parts().len() < 2 {
        return Ok(Vec::new());
    }
    let mut installs = Vec::new();
    for id in targets {
        let Some(feature) = index.features.get(id) else {
            continue;
        };
        let vendor = crate::build::manifest::vendor_in(index, id);
        for tree_path in header_installs(feature, vendor)?.into_keys() {
            installs.push((feature, feature.file(MANIFEST_FILE), tree_path));
        }
    }
    let mut dests = Vec::new();
    for (feature, file, tree_path) in &installs {
        dests.push(crate::build::compose::HeaderDest {
            repo: index.repository_of(&feature.id),
            feature: &feature.id,
            file,
            tree_path,
        });
    }
    Ok(index.header_problems(&dests))
}

fn install_header(
    src: &Path,
    view: &StagedView,
    name: &str,
    tree_path: &str,
    feature_path: &str,
) -> Result<()> {
    let target = src.join(tree_path);
    if target.symlink_metadata().is_ok() {
        bail!("feature {name} installs {tree_path}, which already exists in the kernel tree");
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::copy(view.join(name).join(feature_path), &target)
        .with_context(|| format!("cannot copy {feature_path} of feature {name} to {tree_path}"))?;
    Ok(())
}

/// Installs the headers and stages the built-in features (and the Kconfig of
/// module features that want one) of `planned` from the staged vendor view
/// `view` into the kernel tree `src`; `menu` gives the menus of
/// `lunar/Kconfig`.
/// `generator` names the Rust runtime (the provider and the extension
/// feature) and renders the generated sources: every builtin feature is
/// copied and judged first, then one generate call answers them and the
/// extension layout, and only a checked answer is written.
pub fn integrate(
    src: &Path,
    view: &StagedView,
    planned: &[PlannedFeature],
    macros: &Macros,
    menu: &Menu,
    pins: &Pins,
    generator: &Generator<'_>,
) -> Result<IntegrationRecord> {
    let runtime = generator.runtime;
    let mut headers = Vec::new();
    for feature in planned {
        for (tree_path, feature_path) in &feature.spec.headers {
            install_header(src, view, &feature.spec.name, tree_path, feature_path)?;
            headers.push(tree_path.clone());
        }
    }
    let unselected: BTreeSet<_> = planned
        .iter()
        .flat_map(|feature| header_targets(&feature.spec.v2.manifest))
        .filter(|target| !planned.iter().any(|feature| &feature.spec.name == *target))
        .collect();
    for name in unselected {
        // The vendor of the target among those of its own repository: the
        // root vendor of another repository has the directory "" too.
        let vendor_id = view
            .repo_of(name)
            .vendors
            .iter()
            .filter(|v| v.dir.is_empty() || name.starts_with(&format!("{}/", v.dir)))
            .max_by_key(|v| v.dir.len())
            .map_or(crate::config::LUNAR_VENDOR, |v| v.id.as_str());
        let Some(installs) = installed_headers(&view.join(name), name, vendor_id)? else {
            continue;
        };
        for (tree_path, feature_path) in installs {
            if !headers.contains(&tree_path) {
                install_header(src, view, name, &tree_path, &feature_path)?;
                headers.push(tree_path);
            }
        }
    }
    if !planned.is_empty() {
        headers.extend(install_shared_headers(src, view)?);
    }
    // Always make this a real include dependency. A missing __has_include target is not
    // tracked by ccache direct mode, so adding a consumer could reuse an empty ABI object.
    if runtime.is_some_and(|runtime| planned.iter().any(|f| runtime.is_provider(&f.spec.name)))
        && !headers.iter().any(|path| path == LUNAR_ABI_HEADER)
    {
        let target = src.join(LUNAR_ABI_HEADER);
        if target.symlink_metadata().is_ok() {
            bail!(
                "the default Lunar ABI header {LUNAR_ABI_HEADER} already exists in the kernel tree"
            );
        }
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(
            target,
            "/* SPDX-License-Identifier: GPL-2.0 */\n/* Generated empty Lunar ABI slot; a consumer supplies integrate.headers. */\n",
        )?;
        headers.push(LUNAR_ABI_HEADER.to_string());
    }
    // The extension layout: its header is the one file generated outside
    // a staged feature. The file must be absent and is written with
    // the answers of the generate call of the builtin features.
    let ext_layout = ext_layout(planned, runtime)?;
    let header_target = src.join(ext::HEADER_PATH);
    if ext_layout.is_some() {
        if header_target.symlink_metadata().is_ok() {
            bail!(
                "the generated header {} already exists in the kernel tree",
                ext::HEADER_PATH
            );
        }
        headers.push(ext::HEADER_PATH.to_string());
    }
    // Only a builtin provider stages the layout's Rust module.
    let provider_builtin = runtime.filter(|runtime| {
        planned
            .iter()
            .any(|f| f.mode == FeatureMode::Builtin && f.spec.name == runtime.feature)
    });
    let runtime_unit = |module: Option<generate::LayoutModule>| {
        ext_layout.as_ref().map(|layout| RuntimeUnit {
            request: layout.request(provider_builtin.is_some()),
            module,
        })
    };
    let write_header = |answers: &generate::Answers| -> Result<()> {
        if let Some(files) = &answers.runtime {
            generate::write_layout_header(&header_target, &files.ext_layout_h)?;
        }
        Ok(())
    };
    let builtin: Vec<&str> = planned
        .iter()
        .filter(|f| f.mode == FeatureMode::Builtin)
        .map(|f| f.spec.name.as_str())
        .collect();
    let module_kconfig: Vec<_> = module_features(planned)
        .into_iter()
        .filter_map(|feature| {
            let v2 = &feature.spec.v2;
            (v2.build.flags.module_kconfig && v2.host().is_none()).then_some(v2)
        })
        .collect();
    if builtin.is_empty() && module_kconfig.is_empty() {
        // A builtin provider would be a builtin feature: no layout module.
        let answers = generate::generate(
            generator,
            GenerateMode::Builtin,
            &[],
            runtime_unit(None).as_ref(),
        )?;
        write_header(&answers)?;
        return Ok(IntegrationRecord {
            features: Vec::new(),
            headers,
            hook: None,
            members: BTreeMap::new(),
        });
    }
    let root = src.join(LUNAR_DIR);
    if root.symlink_metadata().is_ok() {
        bail!("the kernel tree already has a {LUNAR_DIR}/ directory");
    }
    check_hosts(planned, FeatureMode::Builtin)?;
    // A contributor has no directory of its own: its files and Kconfig are
    // below its host's, and its Kconfig is sourced in plan order.
    let contributor_kconfig = |feature: &FeatureSpec| -> Result<String> {
        let host = feature.host().expect("a contributor");
        let dir = format!("{}/{}", tree_dir(host), contrib_dir(&feature.name));
        let v2 = &feature.v2;
        fs::create_dir_all(root.join(&dir))?;
        fs::write(
            root.join(&dir).join(KCONFIG_FILE),
            v2.kconfig().map_err(anyhow::Error::msg)?,
        )
        .with_context(|| format!("cannot write the Kconfig of feature {}", feature.name))?;
        Ok(dir)
    };
    // Every builtin feature is copied and judged before anything is
    // generated, then one generate call answers them and the layout, and
    // only a checked answer is written.
    let mut staged = Vec::new();
    for feature in planned.iter().filter(|f| f.mode == FeatureMode::Builtin) {
        if feature.spec.host().is_some() {
            continue;
        }
        let dir = root.join(tree_dir(&feature.spec.name));
        let contributors = contributors_of(planned, &feature.spec.name, FeatureMode::Builtin);
        staged.push(stage_copy(
            view,
            &feature.spec,
            &dir,
            pins,
            generator,
            &contributors,
        )?);
    }
    // The layout's Rust module replaces the provider's committed default.
    // A provider without the default at this path comes from a vendor tree
    // older or newer than this tool; it would build with its own default,
    // the layout without areas. The default is one of the provider's own
    // files, which the plugin may replace; judged before the plugin runs,
    // and again with its answer.
    let layout_rust = match (provider_builtin, &ext_layout) {
        (Some(runtime), Some(_)) => {
            let module = generate::layout_module(&root, runtime);
            let committed = module
                .dir
                .join(&module.path)
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_file());
            if !committed {
                bail!(
                    "{} has no committed {}: the vendor tree and this build tool disagree on where the extension area layout goes",
                    runtime.feature,
                    runtime.declared.ext_layout
                );
            }
            let target = module.target().map_err(|why| {
                anyhow::anyhow!(
                    "{}: the extension area layout cannot replace its ext_layout {why}",
                    runtime.feature
                )
            })?;
            Some((module, target))
        }
        _ => None,
    };
    let (units, index) = feature_units(&staged);
    let answers = generate::generate(
        generator,
        GenerateMode::Builtin,
        &units,
        runtime_unit(layout_rust.as_ref().map(|(module, _)| module.clone())).as_ref(),
    )?;
    drop(units);
    write_header(&answers)?;
    let mut staged = staged.into_iter().zip(index);
    // Each Kconfig directory beside the feature it belongs to.
    let mut config_sources: Vec<(String, &str)> = Vec::new();
    let mut objects = Vec::new();
    let mut members = BTreeMap::new();
    for feature in planned.iter().filter(|f| f.mode == FeatureMode::Builtin) {
        let name = &feature.spec.name;
        if feature.spec.host().is_some() {
            config_sources.push((contributor_kconfig(&feature.spec)?, name));
            continue;
        }
        let contributors = contributors_of(planned, name, FeatureMode::Builtin);
        let (feature, unit) = staged.next().expect("each host was staged");
        let dir = feature.target.clone();
        let added = stage_finish(
            view,
            feature,
            unit.answers(&answers.features),
            None,
            &contributors,
        )?;
        members.insert(name.clone(), added);
        add_feature_flags(&dir, macros)?;
        config_sources.push((tree_dir(name).to_string(), name));
        objects.push(name.as_str());
    }
    for feature in module_kconfig {
        let dir = root.join(tree_dir(&feature.id));
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("Kconfig"),
            feature.kconfig().map_err(anyhow::Error::msg)?,
        )?;
        config_sources.push((tree_dir(&feature.id).to_string(), &feature.id));
        for contributor in contributors_of(planned, &feature.id, FeatureMode::Module) {
            config_sources.push((contributor_kconfig(contributor)?, &contributor.name));
        }
    }
    if let (Some((_, target)), Some(files)) = (&layout_rust, &answers.runtime) {
        let text = files
            .ext_layout_rs
            .as_deref()
            .expect("checked: a builtin provider has the layout's Rust module");
        generate::write_layout_rust(target, text)?;
    }
    let config_sources: Vec<(&str, &str)> = config_sources
        .iter()
        .map(|(dir, id)| (dir.as_str(), *id))
        .collect();
    fs::write(
        root.join("Kconfig"),
        generate_kconfig_of(menu, &config_sources),
    )
    .context("cannot write lunar/Kconfig")?;
    fs::write(root.join("Makefile"), generate_makefile(&objects, macros))
        .context("cannot write lunar/Makefile")?;

    let kbuild_path = src.join("Kbuild");
    let makefile_path = src.join("Makefile");
    let kconfig_path = src.join("Kconfig");
    let hooked = hook_top_level(&TopLevel {
        kbuild: read_optional(&kbuild_path)?,
        makefile: fs::read_to_string(&makefile_path)
            .with_context(|| format!("cannot read {}", makefile_path.display()))?,
        kconfig: fs::read_to_string(&kconfig_path)
            .with_context(|| format!("cannot read {}", kconfig_path.display()))?,
    })?;
    match hooked.point {
        HookPoint::Kbuild(_) => fs::write(&kbuild_path, hooked.kbuild.unwrap_or_default())
            .context("cannot write Kbuild")?,
        HookPoint::Makefile(_) => {
            fs::write(&makefile_path, hooked.makefile).context("cannot write Makefile")?
        }
    }
    fs::write(&kconfig_path, hooked.kconfig).context("cannot write Kconfig")?;
    Ok(IntegrationRecord {
        features: builtin.iter().map(ToString::to_string).collect(),
        headers,
        hook: Some(hooked.point),
        members,
    })
}

/// Copies the top-level `include/` of each staged repository, when it has
/// one (headers that the features of every brand share), lunar's first,
/// into the kernel tree's `include/`, where `#include <lunar/…>` finds
/// them without extra flags. An existing file is never overwritten, also
/// one that another repository installed. Returns the installed tree
/// paths.
fn install_shared_headers(src: &Path, view: &StagedView) -> Result<Vec<String>> {
    let mut installed = Vec::new();
    for repo in view.repos() {
        let owned = |path: &str| view.repo_of(path).id == repo.id;
        install_repo_headers(src, &repo.dir, &owned, &mut installed)?;
    }
    installed.sort();
    Ok(installed)
}

/// [`install_shared_headers`] of the repository staged in `root`, the
/// installed tree paths added to `installed`. A path with a backslash or
/// a name that is empty, `.` or `..`, and a path the repository does not
/// own (`owned`: another repository's `include/<namespace>/`, or for
/// another repository anything outside its own), is refused before any
/// header of the repository is installed. The index checked the same
/// rules, but the staged copy of a working tree is what gets installed.
fn install_repo_headers(
    src: &Path,
    root: &Path,
    owned: &dyn Fn(&str) -> bool,
    installed: &mut Vec<String>,
) -> Result<()> {
    let from = root.join(crate::build::index::INCLUDE_DIR);
    if !from.is_dir() {
        return Ok(());
    }
    let mut headers = Vec::new();
    let mut stack = vec![from.clone()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path.strip_prefix(root).unwrap_or(&path);
            let Some(tree_path) = relative.to_str() else {
                bail!(
                    "the vendor header {} has a name that is not UTF-8; it is not installed",
                    relative.display()
                );
            };
            if !crate::build::compose::plain_path(tree_path) {
                bail!(
                    "the vendor header {tree_path} has a backslash or a name that is empty, . or ..; it is not installed"
                );
            }
            if !owned(tree_path) {
                bail!(
                    "the vendor header {tree_path} lies in the include directory of another repository; it is not installed"
                );
            }
            headers.push((path.clone(), tree_path.to_string()));
        }
    }
    for (path, tree_path) in headers {
        let target = src.join(&tree_path);
        if target.symlink_metadata().is_ok() {
            bail!("the vendor header {tree_path} already exists in the kernel tree");
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::copy(&path, &target)
            .with_context(|| format!("cannot copy the vendor header {tree_path}"))?;
        installed.push(tree_path);
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PatchSpec {
    pub origin: String,
    pub display: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct PatchRecord {
    pub origin: String,
    pub path: String,
    pub sha256: String,
}

pub fn collect_patches(
    planned: &[PlannedFeature],
    view: &StagedView,
    source: &Source,
    profile_patches: &[String],
    project_root: &Path,
) -> Result<Vec<PatchSpec>, ConfigError> {
    let mut patches = Vec::new();
    let mut problems = Vec::new();
    for feature in planned {
        let list = feature
            .spec
            .patches
            .get(&source.id)
            .or_else(|| feature.spec.patches.get(&source.kmi.branch));
        for patch in list.into_iter().flatten() {
            let path = view.join(&feature.spec.name).join(patch);
            if !path.is_file() {
                problems.push(format!(
                    "patch {}/{patch} does not exist",
                    feature.spec.name
                ));
            }
            patches.push(PatchSpec {
                origin: format!("feature:{}", feature.spec.name),
                display: format!("{}/{patch}", feature.spec.name),
                path,
            });
        }
    }
    for patch in profile_patches {
        let path = project_root.join(patch);
        if !is_relative_path(patch) || !path.is_file() {
            problems.push(format!(
                "profile patch {patch:?} is not a readable file relative to the project directory"
            ));
        }
        patches.push(PatchSpec {
            origin: "profile".to_string(),
            display: patch.clone(),
            path,
        });
    }
    if problems.is_empty() {
        Ok(patches)
    } else {
        Err(ConfigError::many(problems)
            .with_hint("add the missing patch files or correct their paths"))
    }
}

pub(crate) fn patch_queue(
    planned: &[PlannedFeature],
    view: &StagedView,
    source: &Source,
    profile: &crate::config::Profile,
    project_root: &Path,
) -> Result<Vec<PatchSpec>, ConfigError> {
    collect_patches(planned, view, source, &profile.patches, project_root)
}

pub fn apply_patches(tmp: &Path, src: &Path, patches: &[PatchSpec]) -> Result<Vec<PatchRecord>> {
    let mut records = Vec::new();
    for patch in patches {
        let path = patch.path.to_string_lossy();
        git::run_in(tmp, src, &["apply", "--whitespace=nowarn", path.as_ref()]).with_context(
            || format!("patch {} ({}) failed to apply", patch.display, patch.origin),
        )?;
        records.push(PatchRecord {
            origin: patch.origin.clone(),
            path: patch.display.clone(),
            sha256: content::sha256_file(&patch.path)?,
        });
    }
    Ok(records)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureRecord {
    pub name: String,
    /// The lunar.toml entry ID of the repository with features it comes
    /// from.
    #[serde(default)]
    pub repository: String,
    pub mode: FeatureMode,
    pub summary: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub crc_overrides: BTreeMap<String, String>,
    /// `[boot] binds`, which `lunar kmi check` compares with the aliases of
    /// the built modules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binds: Option<crate::build::manifest::manifest::Binds>,
    /// Whether its final `enable` is on: `requires` of a plugin that runs
    /// against the build counts only an active feature. lunar writes it for
    /// every feature; a record without it comes from an older lunar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
}

/// The CRC overrides of a build's features; `lunar kmi check` reads them back from build.json.
pub fn crc_overrides(features: &[FeatureRecord]) -> Result<Vec<kmi::CrcOverride>> {
    let mut overrides: Vec<kmi::CrcOverride> = Vec::new();
    for feature in features {
        for (symbol, crc) in &feature.crc_overrides {
            if let Some(other) = overrides.iter().find(|o| &o.symbol == symbol) {
                bail!(
                    "features {} and {} both declare the CRC of {symbol}",
                    other.feature,
                    feature.name
                );
            }
            overrides.push(kmi::CrcOverride {
                symbol: symbol.clone(),
                crc: kmi::normalize_crc(crc),
                feature: feature.name.clone(),
            });
        }
    }
    Ok(overrides)
}

/// The records of the features `planned`, those in `inactive` not active,
/// each with the repository that `view` staged it from.
pub fn feature_records(
    planned: &[PlannedFeature],
    inactive: &BTreeSet<String>,
    view: &StagedView,
) -> Vec<FeatureRecord> {
    planned
        .iter()
        .map(|f| FeatureRecord {
            active: Some(!inactive.contains(&f.spec.name)),
            name: f.spec.name.clone(),
            repository: view.repo_of(&f.spec.name).id.clone(),
            mode: f.mode,
            summary: f.spec.summary.clone(),
            crc_overrides: f.spec.crc_overrides.clone(),
            binds: f
                .spec
                .v2
                .manifest
                .boot
                .binds
                .as_ref()
                .map(|binds| binds.get_ref().clone()),
        })
        .collect()
}

/// The working trees that `lunar build --bless` writes, by the lunar.toml
/// entry ID of their repository.
pub type BlessRoots = BTreeMap<String, PathBuf>;

#[derive(Debug, Clone)]
pub struct FeatureJob {
    /// Where each repository with features of the build is staged, with
    /// the vendors whose `allow/` it holds.
    pub view: StagedView,
    /// The menus of the generated `lunar/Kconfig` ([`Menu`]).
    pub menu: Menu,
    pub planned: Vec<PlannedFeature>,
    pub macros: Macros,
    pub patches: Vec<PatchSpec>,
    /// The unsafe keys the profile turns on ([`crate::plugin::keys`]).
    pub unsafe_keys: Vec<crate::plugin::keys::UnsafeKey>,
    /// The modules the build expects not to load ([`crate::build::not_loaded`]).
    pub not_loaded: crate::build::not_loaded::ModulesNotLoaded,
    pub providers: crate::build::capability::Providers,
    /// The embed stage: the features embed plugins write and the module
    /// groups lunar builds and signs; `None` when neither is selected.
    pub embed: Option<std::sync::Arc<crate::build::embed::EmbedJob>>,
    /// The stock module set of the device, for the symbol versions of the
    /// features' `[stock] uses`; `None` without one.
    pub stock: Option<crate::build::stock_symbols::StockSet>,
    /// The vendor working trees that `lunar build --bless` writes the
    /// derived kernel types into, by repository; `None` without `--bless`.
    pub bless: Option<BlessRoots>,
    /// The command that blesses the kernel types of this build.
    pub bless_command: String,
    /// The source checks of the planned features that use the lunar
    /// crates; `None` without a vendor index.
    pub scan: Option<std::sync::Arc<crate::kmi::scan::ScanJob>>,
}

impl FeatureJob {
    /// The Rust runtime of the staged vendor view; `None` without one or
    /// without a vendor index.
    pub fn runtime(&self) -> Option<&Runtime> {
        self.scan.as_ref()?.units.runtime.as_ref()
    }

    /// What staging generates with: the runtime of the staged vendor view,
    /// the planned features in its scope and its checked plugin; nothing
    /// in scope without a vendor index.
    pub fn generator(&self) -> Generator<'_> {
        match self.scan.as_deref() {
            Some(job) => Generator {
                runtime: job.units.runtime.as_ref(),
                scope: generate::Scope::Units(&job.units.inside),
                source: job
                    .runner
                    .as_ref()
                    .map(|runner| runner.provider() as &dyn generate::GenerateSource),
            },
            None => Generator::none(),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::build::manifest::{BuildSpec, Options};

    pub(in crate::build) fn manifest_spec(
        id: &str,
        manifest_extra: &str,
        config: &str,
        build: &str,
    ) -> FeatureSpec {
        let v2 = Arc::new(V2Feature {
            id: id.to_string(),
            manifest: Manifest::parse(&format!(
                "name = {id:?}\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n{manifest_extra}"
            ))
            .unwrap(),
            options: Options::parse(id, config).unwrap(),
            build: BuildSpec::parse(build).unwrap(),
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Default::default(),
        });
        let manifest = &v2.manifest;
        FeatureSpec {
            name: id.to_string(),
            summary: manifest.name.clone(),
            modes: manifest.support.modes.clone(),
            branches: manifest.support.branches.clone(),
            requires: manifest.relations.requires.clone(),
            replaces_modules: v2.replaced_modules(),
            headers: manifest.integrate.headers.clone(),
            patches: manifest.integrate.patches.clone(),
            crc_overrides: manifest
                .kmi
                .override_crcs(crate::source::version::Date::today_utc()),
            aliases: manifest.aliases.clone(),
            v2,
        }
    }

    /// The module feature `tests/<name>`, staged from `vendor`, whose one
    /// object `<name>` has the Rust root `main.rs` that declares the trace
    /// system `<name>`.
    fn traced_module(vendor: &Path, name: &str) -> PlannedFeature {
        traced(vendor, name, FeatureMode::Module, name)
    }

    /// [`traced_module`] in `mode`, with the object named `object`.
    fn traced(vendor: &Path, name: &str, mode: FeatureMode, object: &str) -> PlannedFeature {
        use lunar_plugin_api::scan::{TraceDecls, TraceFile, TraceParse, TraceSystem};
        let id = format!("tests/{name}");
        fs::create_dir_all(vendor.join(&id)).unwrap();
        fs::write(vendor.join(&id).join("main.rs"), "// main\n").unwrap();
        let modes = match mode {
            FeatureMode::Builtin => "builtin",
            FeatureMode::Module => "module",
        };
        let mut spec = manifest_spec(
            &id,
            &format!("[support]\nmodes = [\"{modes}\"]\nbranches = [\"*\"]\n"),
            "[enable]\ntype = \"tristate\"\n",
            &format!(
                "[rust]\n[[object]]\nname = \"{object}\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n"
            ),
        );
        let v2 = Arc::make_mut(&mut spec.v2);
        Arc::make_mut(&mut v2.facts).trace_decls = Ok(TraceDecls {
            files: vec![TraceFile {
                path: "main.rs".to_string(),
                parsed: TraceParse::System {
                    system: TraceSystem {
                        name: name.to_string(),
                        ..TraceSystem::default()
                    },
                },
            }],
        });
        PlannedFeature {
            spec,
            mode,
            layer_config: false,
        }
    }

    /// An answer for the traced module `name`: its trace C file, the types
    /// appended to its staged root and `.` as an include directory;
    /// `foreign` appends to a file the request does not name.
    fn traced_answer(name: &str, foreign: bool) -> GenerateUnitResult {
        use lunar_plugin_api::generate::{GeneratedFile, GeneratedFlags, Member};
        let root = if foreign {
            "elsewhere.rs".to_string()
        } else {
            format!("{name}_main.rs")
        };
        GenerateUnitResult {
            id: format!("tests/{name}"),
            files: vec![GeneratedFile {
                path: "lunar_traces.gen.c".to_string(),
                text: "/* traces */\n".to_string(),
            }],
            append: vec![GeneratedFile {
                path: root,
                text: "// types\n".to_string(),
            }],
            members: vec![Member {
                object: name.to_string(),
                file: "lunar_traces.gen.c".to_string(),
                index: 1,
            }],
            flags: GeneratedFlags {
                local_include_dirs: vec![".".to_string()],
            },
            ..GenerateUnitResult::default()
        }
    }

    #[test]
    fn g3k_staging_writes_nothing_generated_until_every_answer_is_checked() {
        use crate::build::generate::{Scope, StaticGenerate};
        use lunar_plugin_api::generate::{GENERATE_SCHEMA_VERSION, GenerateResult};
        let case = std::env::temp_dir().join(format!("lunar-g3k-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        let vendor = case.join("vendor");
        let planned = [traced_module(&vendor, "one"), traced_module(&vendor, "two")];
        let macros = Macros::new(&source(), Flavor::Gki, None, "2026.10.1").unwrap();
        let runtime = crate::build::rust_runtime::lunar();
        let stage = |bad: bool, mod_dir: &Path| {
            let answer = StaticGenerate(
                move |context: &lunar_plugin_api::generate::GenerateContext| {
                    assert_eq!(context.mode, GenerateMode::Module);
                    assert_eq!(context.units.len(), 2, "one call for every module");
                    GenerateResult {
                        schema_version: GENERATE_SCHEMA_VERSION,
                        units: vec![traced_answer("one", false), traced_answer("two", bad)],
                    }
                },
            );
            let generator = Generator {
                runtime: Some(&runtime),
                scope: Scope::All("lunar"),
                source: Some(&answer),
            };
            stage_modules(
                mod_dir,
                &StagedView::single(&vendor, Vec::new()),
                &planned,
                &macros,
                &Pins::default(),
                &generator,
            )
        };
        // The second module's answer is bad: the first one's, good, is not
        // written either.
        let mod_dir = case.join("bad");
        let err = stage(true, &mod_dir).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "plugin.hook_failed",
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("tests/two: it appends to \"elsewhere.rs\""),
            "{err:#}"
        );
        let one = mod_dir.join("tests/one");
        assert!(!one.join("lunar_traces.gen.c").exists());
        assert_eq!(
            fs::read_to_string(one.join("one_main.rs")).unwrap(),
            "// main\n"
        );
        assert!(!one.join("Kbuild").exists());
        // With both good, both are written.
        let mod_dir = case.join("good");
        let staged = stage(false, &mod_dir).unwrap();
        assert_eq!(staged.len(), 2);
        for name in ["one", "two"] {
            let dir = mod_dir.join("tests").join(name);
            assert!(dir.join("lunar_traces.gen.c").is_file());
            assert_eq!(
                fs::read_to_string(dir.join(format!("{name}_main.rs"))).unwrap(),
                "// main\n// types\n"
            );
            let kbuild = fs::read_to_string(dir.join("Kbuild")).unwrap();
            assert!(kbuild.contains(" lunar_traces.gen.o\n"), "{kbuild}");
        }
        fs::remove_dir_all(&case).unwrap();
    }

    #[test]
    fn a_rust_contributor_is_its_own_generate_unit_below_its_host() {
        use crate::build::generate::{Scope, StaticGenerate};
        use lunar_plugin_api::generate::{
            DerivedEntry, GENERATE_SCHEMA_VERSION, GenerateResult, GeneratedFile, GlueEntry,
            Member, ObjectGlue,
        };
        let case = std::env::temp_dir().join(format!("lunar-rust-contrib-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        let vendor = case.join("vendor");
        let modes = "[support]\nmodes = [\"module\"]\nbranches = [\"*\"]\n";
        let enable = "[enable]\ntype = \"tristate\"\n";
        for (file, text) in [
            ("tests/host/main.rs", "// host\n"),
            ("oems/acme/qos/main.rs", "// qos\n"),
            (
                "oems/acme/qos/qos.h",
                "int qos_level(int x);\nint qos_level_rs(int x);\n",
            ),
        ] {
            fs::create_dir_all(vendor.join(file).parent().unwrap()).unwrap();
            fs::write(vendor.join(file), text).unwrap();
        }
        let host = manifest_spec(
            "tests/host",
            modes,
            &format!("{enable}[oem_hooks]\ntype = \"bool\"\n"),
            "[[object]]\nname = \"host\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
        );
        let mut qos = manifest_spec(
            "oems/acme/qos",
            &format!("{modes}[relations]\nrequires = [\"tests/host\"]\n"),
            enable,
            "contribute = [{ host = \"tests/host\", object = \"host\", glue = true, sources = [\"main.rs\"], when = \"enable\", branches = [\"android16-6.12\"] }]\n",
        );
        // The facts the plugin answers for its sources: nothing but files.
        let spec = &qos.v2.build;
        let unit = lunar_plugin_api::scan::ScanUnit {
            id: qos.name.clone(),
            files: vec!["main.rs".to_string(), "qos.h".to_string()],
            rust_roots: crate::plugin::scan_facts::rust_roots(spec),
            ..Default::default()
        };
        let facts = crate::plugin::scan_facts::empty_facts(&unit);
        Arc::make_mut(&mut qos.v2).facts =
            Arc::new(FeatureFacts::of_answer(&facts, &BTreeMap::new()));
        // Derived from its sources when the feature is loaded: the C hook
        // qos_level that calls the Rust qos_level_rs.
        Arc::make_mut(&mut qos.v2).build.contribute[0]
            .get_mut()
            .derived_glue = Some(ObjectGlue {
            entries: vec![DerivedEntry {
                entry: GlueEntry::Callback {
                    prototype: "int qos_level(int x)".to_string(),
                    target: "qos_level_rs".to_string(),
                    args: None,
                },
                header: Some("qos.h".to_string()),
                target_header: Some("qos.h".to_string()),
            }],
            helpers: Vec::new(),
        });
        let planned = [host, qos].map(|spec| PlannedFeature {
            spec,
            mode: FeatureMode::Module,
            layer_config: false,
        });
        let answer = StaticGenerate(|context: &lunar_plugin_api::generate::GenerateContext| {
            let ids: Vec<&str> = context.units.iter().map(|u| u.id.as_str()).collect();
            assert_eq!(ids, ["oems/acme/qos"], "the host generates nothing");
            GenerateResult {
                schema_version: GENERATE_SCHEMA_VERSION,
                units: vec![GenerateUnitResult {
                    id: "oems/acme/qos".to_string(),
                    files: vec![GeneratedFile {
                        path: "qos_glue.gen.c".to_string(),
                        text: "/* glue */\n".to_string(),
                    }],
                    // Where the plugin puts the unit of a Rust object: after
                    // its leaf, the only source.
                    members: vec![Member {
                        object: "qos".to_string(),
                        file: "qos_glue.gen.c".to_string(),
                        index: 1,
                    }],
                    ..GenerateUnitResult::default()
                }],
            }
        });
        let runtime = crate::build::rust_runtime::lunar();
        let generator = Generator {
            runtime: Some(&runtime),
            scope: Scope::All("lunar"),
            source: Some(&answer),
        };
        let macros = Macros::new(&source(), Flavor::Gki, None, "2026.10.1").unwrap();
        let mod_dir = case.join("out");
        let staged = stage_modules(
            &mod_dir,
            &StagedView::single(&vendor, Vec::new()),
            &planned,
            &macros,
            &Pins::default(),
            &generator,
        )
        .unwrap();
        assert_eq!(staged.len(), 1, "the contributor has no module of its own");
        let host = mod_dir.join("tests/host");
        let contrib = host.join("contrib/oems/acme/qos");
        assert_eq!(
            fs::read_to_string(contrib.join("qos_glue.gen.c")).unwrap(),
            "/* glue */\n"
        );
        assert_eq!(
            fs::read_to_string(contrib.join("qos_main.rs")).unwrap(),
            "// qos\n"
        );
        assert!(!contrib.join("main.rs").exists());
        assert!(contrib.join("qos.h").is_file());
        let kbuild = fs::read_to_string(host.join("Kbuild")).unwrap();
        assert!(
            kbuild.contains("# contribution of oems/acme/qos\nifeq ($(VERSION).$(PATCHLEVEL),6.12)\nhost-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_QOS)) += contrib/oems/acme/qos/qos_main.o contrib/oems/acme/qos/qos_glue.gen.o\nCFLAGS_contrib/oems/acme/qos/qos_glue.gen.o += -I$(src)\nendif\n"),
            "{kbuild}"
        );
        fs::remove_dir_all(&case).unwrap();
    }

    #[test]
    fn g3_a_created_file_that_cannot_be_made_fails_before_any_write() {
        use crate::build::generate::{Scope, StaticGenerate};
        use lunar_plugin_api::generate::{GENERATE_SCHEMA_VERSION, GenerateResult, GeneratedFile};
        let case = std::env::temp_dir().join(format!("lunar-g3-made-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        let macros = Macros::new(&source(), Flavor::Gki, None, "2026.10.1").unwrap();
        let runtime = crate::build::rust_runtime::lunar();
        let long = format!("{}.gen.c", "a".repeat(300));
        let bad = [
            (long.as_str(), "lunar cannot check that it does not exist"),
            (
                "gone/x.gen.c",
                "its directory is not a directory of the staged feature",
            ),
        ];
        for mode in [FeatureMode::Builtin, FeatureMode::Module] {
            for (i, (path, why)) in bad.iter().enumerate() {
                let tag = format!("{mode:?}-{i}");
                let vendor = case.join(&tag).join("vendor");
                // The object of the second feature is in gone/, which does
                // not exist.
                let planned = [
                    traced(&vendor, "one", mode, "one"),
                    traced(&vendor, "two", mode, "gone/two"),
                ];
                let answer = StaticGenerate(
                    move |context: &lunar_plugin_api::generate::GenerateContext| {
                        let mut two = traced_answer("two", false);
                        two.members[0].object = "gone/two".to_string();
                        two.files.push(GeneratedFile {
                            path: path.to_string(),
                            text: "/* x */\n".to_string(),
                        });
                        GenerateResult {
                            schema_version: GENERATE_SCHEMA_VERSION,
                            units: context
                                .units
                                .iter()
                                .map(|unit| match unit.id.as_str() {
                                    "tests/one" => traced_answer("one", false),
                                    _ => two.clone(),
                                })
                                .collect(),
                        }
                    },
                );
                let generator = Generator {
                    runtime: Some(&runtime),
                    scope: Scope::All("lunar"),
                    source: Some(&answer),
                };
                let out = case.join(&tag).join("out");
                let (err, one) = match mode {
                    FeatureMode::Builtin => {
                        fs::create_dir_all(&out).unwrap();
                        let err = integrate(
                            &out,
                            &StagedView::single(&vendor, Vec::new()),
                            &planned,
                            &macros,
                            &Menu::new("LunarKernel"),
                            &Pins::default(),
                            &generator,
                        )
                        .unwrap_err();
                        (err, out.join("lunar/tests/one"))
                    }
                    FeatureMode::Module => {
                        let err = stage_modules(
                            &out,
                            &StagedView::single(&vendor, Vec::new()),
                            &planned,
                            &macros,
                            &Pins::default(),
                            &generator,
                        )
                        .unwrap_err();
                        (err, out.join("tests/one"))
                    }
                };
                assert_eq!(
                    crate::infra::error::error_report(&err).code,
                    "plugin.hook_failed",
                    "{tag}: {err:#}"
                );
                assert!(format!("{err:#}").contains(why), "{tag}: {err:#}");
                assert!(one.join("one_main.rs").is_file(), "{tag}: staged");
                assert!(!one.join("lunar_traces.gen.c").exists(), "{tag}");
                assert_eq!(
                    fs::read_to_string(one.join("one_main.rs")).unwrap(),
                    "// main\n",
                    "{tag}"
                );
            }
        }
        fs::remove_dir_all(&case).unwrap();
    }

    #[test]
    fn each_repository_installs_its_shared_headers_and_none_overwrites_another() {
        let case =
            std::env::temp_dir().join(format!("lunar-shared-headers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        let write = |path: PathBuf| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "#define X 1\n").unwrap();
        };
        write(case.join("lunar/include/lunar/a.h"));
        write(case.join("acme/include/acme/b.h"));
        let repo = |id: &str, namespace: &str| crate::build::staged::StagedRepo {
            id: id.to_string(),
            namespace: namespace.to_string(),
            dir: case.join(id),
            vendors: Vec::new(),
        };
        let view = StagedView::new(vec![repo("lunar", ""), repo("acme", "acme")]);
        let src = case.join("src");
        let installed = install_shared_headers(&src, &view).unwrap();
        assert_eq!(installed, ["include/acme/b.h", "include/lunar/a.h"]);
        assert!(src.join("include/acme/b.h").is_file());
        // A header the kernel tree already has is refused.
        let src = case.join("src2");
        write(src.join("include/lunar/a.h"));
        let err = install_shared_headers(&src, &view).unwrap_err();
        assert!(
            format!("{err:#}").contains("the vendor header include/lunar/a.h already exists"),
            "{err:#}"
        );
        // A staged header outside the include directory of its own
        // repository is refused before anything of the repository is
        // installed: acme's below lunar's, lunar's below acme's.
        for (stray, tag, first) in [
            ("acme/include/lunar/z/x.h", "acme", "include/acme/b.h"),
            ("lunar/include/acme/z/x.h", "lunar", "include/lunar/a.h"),
        ] {
            write(case.join(stray));
            let src = case.join(format!("src-{tag}"));
            let err = install_shared_headers(&src, &view).unwrap_err();
            assert!(
                format!("{err:#}").contains("lies in the include directory of another repository"),
                "{tag}: {err:#}"
            );
            assert!(!src.join(first).exists(), "{tag}");
            fs::remove_file(case.join(stray)).unwrap();
        }
        // A backslash is no separator: a header named with one is refused
        // before anything of its repository is installed (b.h is found
        // first: files before subdirectories).
        write(case.join("acme/include/acme/z/..\\..\\c.h"));
        let src = case.join("src3");
        let err = install_shared_headers(&src, &view).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("the vendor header include/acme/z/..\\..\\c.h has a backslash"),
            "{err:#}"
        );
        assert!(!src.join("c.h").exists());
        assert!(!src.join("include/acme").exists());
        fs::remove_dir_all(&case).unwrap();
    }

    #[test]
    fn conflicting_crc_overrides_are_rejected() {
        let record = |name: &str| FeatureRecord {
            name: name.to_string(),
            repository: "lunar".to_string(),
            mode: FeatureMode::Builtin,
            summary: String::new(),
            crc_overrides: BTreeMap::from([("zs_malloc".to_string(), "0x1234ABCD".to_string())]),
            binds: None,
            active: Some(true),
        };
        let one = crc_overrides(&[record("a")]).unwrap();
        assert_eq!(one[0].crc, "0x1234abcd");
        let err = crc_overrides(&[record("a"), record("b")]).unwrap_err();
        assert!(
            err.to_string()
                .contains("a and b both declare the CRC of zs_malloc")
        );
    }

    fn source() -> Source {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../templates/project/sources/android14-6.1.toml"),
        )
        .unwrap();
        toml::from_str(&text).unwrap()
    }

    fn refs(items: &[(&str, FeatureMode)]) -> Vec<FeatureRef> {
        items
            .iter()
            .map(|(name, mode)| FeatureRef {
                name: name.to_string(),
                mode: *mode,
            })
            .collect()
    }

    fn specs() -> BTreeMap<String, FeatureSpec> {
        let hooks = manifest_spec(
            "lunar_hooks",
            "[support]\nmodes = [\"builtin\"]\nbranches = [\"android13-5.15\"]\n",
            "[enable]\ntype = \"bool\"\ndefault = true\n",
            "",
        );
        let info = manifest_spec(
            "lunar_info",
            "[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[relations]\nrequires = [\"lunar_hooks\"]\n[integrate.headers]\n\"include/trace/hooks/x.h\" = \"include/x.h\"\n[preset]\nenable = \"y\"\n",
            "[enable]\ntype = \"tristate\"\n",
            "",
        );
        [hooks, info].map(|spec| (spec.name.clone(), spec)).into()
    }

    #[test]
    fn builtin_tristate_m_preset_is_rejected() {
        let temp = std::env::temp_dir().join(format!("lunar-e2-preset-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(
            temp.as_path().join("manifest.toml"),
            r#"
name = "Provider fixture"
authors = ["test"]
license = { spdx = "GPL-2.0" }
[origin]
kind = "original"
[support]
modes = ["builtin", "module"]
branches = ["*"]
[preset]
enable = "m"
"#,
        )
        .unwrap();
        std::fs::write(
            temp.as_path().join("config.toml"),
            r#"
[enable]
title = "Provider"
"#,
        )
        .unwrap();
        std::fs::write(
            temp.as_path().join("build.toml"),
            r#"
[[object]]
name = "provider"
sources = ["provider.c"]
when = "enable"
"#,
        )
        .unwrap();
        std::fs::write(
            temp.join("README.md"),
            "# Provider fixture\n\nA real v2 tristate preset.\n",
        )
        .unwrap();
        let load = || {
            load_v2(
                temp.as_path(),
                "tests/provider",
                false,
                Vendors::OnDisk { runtime: None },
                &Default::default(),
            )
            .unwrap()
        };
        let spec = load();
        let specs = BTreeMap::from([(spec.name.clone(), spec)]);
        let err = plan(
            &refs(&[("tests/provider", FeatureMode::Builtin)]),
            &specs,
            &source(),
            "p",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("E-BUILTIN-TRISTATE-M"), "{err}");
        assert!(
            plan(
                &refs(&[("tests/provider", FeatureMode::Module)]),
                &specs,
                &source(),
                "p"
            )
            .is_ok()
        );
        let path = temp.as_path().join("manifest.toml");
        std::fs::write(
            &path,
            std::fs::read_to_string(&path)
                .unwrap()
                .replace("enable = \"m\"", "enable = \"y\""),
        )
        .unwrap();
        let spec = load();
        assert!(
            spec.config_lines()
                .contains(&"CONFIG_LUNAR_TESTS_PROVIDER=y".to_string())
        );
        assert!(
            spec.v2
                .module_args()
                .unwrap()
                .contains(&"CONFIG_LUNAR_TESTS_PROVIDER=m".to_string())
        );
        let specs = BTreeMap::from([(spec.name.clone(), spec)]);
        assert!(
            plan(
                &refs(&[("tests/provider", FeatureMode::Builtin)]),
                &specs,
                &source(),
                "p"
            )
            .is_ok()
        );
        std::fs::remove_dir_all(&temp).unwrap();
    }
    #[test]
    fn plan_checks_exists_mode_branch_and_requires() {
        let source = source();
        let all = specs();
        let without_hooks = plan(
            &refs(&[("lunar_info", FeatureMode::Builtin)]),
            &all,
            &source,
            "p",
        )
        .unwrap();
        let problems = crate::build::relations::check(
            &Default::default(),
            &without_hooks,
            &config_requests(&without_hooks, &[], &[]),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].is_error(), "{problems:?}");
        assert_eq!(
            problems[0].message,
            "requires chain lunar_info -> lunar_hooks: lunar_hooks is not selected"
        );

        let err = plan(
            &refs(&[
                ("lunar_hooks", FeatureMode::Module),
                ("lunar_info", FeatureMode::Builtin),
                ("missing", FeatureMode::Builtin),
            ]),
            &all,
            &source,
            "p",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not support mode module"), "{err}");
        assert!(
            err.contains("does not support KMI branch android14-6.1"),
            "{err}"
        );
        assert!(err.contains("feature missing does not exist"), "{err}");

        let mut ok = all.clone();
        ok.get_mut("lunar_hooks").unwrap().branches = vec!["*".to_string()];
        let planned = plan(
            &refs(&[
                ("lunar_hooks", FeatureMode::Builtin),
                ("lunar_info", FeatureMode::Module),
            ]),
            &ok,
            &source,
            "p",
        )
        .unwrap();
        assert_eq!(planned.len(), 2);
        assert_eq!(
            module_features(&planned)
                .iter()
                .map(|f| f.spec.name.as_str())
                .collect::<Vec<_>>(),
            ["lunar_info"]
        );
        let fragment = config_fragment(&planned, &[]);
        assert!(fragment.is_none());
        let both = plan(
            &refs(&[
                ("lunar_hooks", FeatureMode::Builtin),
                ("lunar_info", FeatureMode::Builtin),
            ]),
            &ok,
            &source,
            "p",
        )
        .unwrap();
        let fragment = config_fragment(&both, &["CONFIG_X=y".to_string()]).unwrap();
        assert_eq!(fragment.text, "CONFIG_LUNAR_LUNAR_INFO=y\nCONFIG_X=y\n");
        // A failed .config assertion names the feature, or for an added
        // line only what kind of line it is.
        assert_eq!(
            fragment.origins["CONFIG_LUNAR_LUNAR_INFO"],
            "feature lunar_info"
        );
        assert_eq!(fragment.origins["CONFIG_X"], "the build");
        assert_eq!(
            config_fragment(&planned, &["CONFIG_X=y".to_string()])
                .unwrap()
                .text,
            "CONFIG_X=y\n"
        );
    }

    #[test]
    fn plan_rejects_duplicates_and_header_collisions() {
        let source = source();
        let mut all = specs();
        all.get_mut("lunar_hooks").unwrap().branches = vec!["*".to_string()];
        all.get_mut("lunar_hooks").unwrap().headers.insert(
            "include/trace/hooks/x.h".to_string(),
            "include/y.h".to_string(),
        );
        let err = plan(
            &refs(&[
                ("lunar_hooks", FeatureMode::Builtin),
                ("lunar_info", FeatureMode::Builtin),
                ("lunar_info", FeatureMode::Builtin),
            ]),
            &all,
            &source,
            "p",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("listed more than once"), "{err}");
        assert!(
            err.contains("both install include/trace/hooks/x.h"),
            "{err}"
        );
    }

    #[test]
    fn macros_are_quoted_for_kbuild() {
        let source = source();
        let macros = Macros::new(&source, Flavor::Gki, None, "2026.10.1").unwrap();
        assert_eq!(macros.android_version, 14);
        assert_eq!(macros.kmi_generation, 11);
        assert_eq!(
            macros.ccflags(),
            "-DLUNAR_ANDROID_VERSION=14 -DLUNAR_KMI_GENERATION=11 -DLUNAR_OGKI=0 -DLUNAR_SOURCE_ID=\\\"android14-6.1\\\""
        );
        assert_eq!(
            macros.ccflags_for(MacroUses { version: true }),
            format!(
                "{} -DLUNAR_PRODUCT_VERSION=\\\"2026.10.1\\\"",
                macros.ccflags()
            )
        );
        assert_eq!(macros.ccflags_for(MacroUses::default()), macros.ccflags());
        let ogki = Macros::new(&source, Flavor::Ogki, None, "nightly.20261024").unwrap();
        assert!(ogki.ccflags().contains("-DLUNAR_OGKI=1"));
        assert!(Macros::new(&source, Flavor::Gki, None, "a b").is_err());
        assert!(Macros::new(&source, Flavor::Gki, None, "x\"y").is_err());
    }

    #[test]
    fn generated_files() {
        let macros = Macros::new(&source(), Flavor::Gki, None, "2026.10.1").unwrap();
        let kconfig = generate_kconfig(&Menu::new("LunarKernel"), &["lunar_hooks", "lunar_info"]);
        assert!(kconfig.contains("menu \"LunarKernel\"\n\nsource \"lunar/lunar_hooks/Kconfig\"\nsource \"lunar/lunar_info/Kconfig\"\n\nendmenu\n"));
        let makefile = generate_makefile(&["lunar_hooks", "lunar_info"], &macros);
        assert!(makefile.starts_with("# SPDX-License-Identifier: GPL-2.0\n"));
        assert!(makefile.contains("\nsubdir-ccflags-y += -DLUNAR_ANDROID_VERSION=14 "));
        assert!(makefile.ends_with("obj-y += lunar_hooks/\nobj-y += lunar_info/\n"));
    }

    #[test]
    fn each_other_repository_with_sources_gets_a_submenu() {
        let sub = |namespace: &str, title: &str| SubMenu {
            namespace: namespace.to_string(),
            title: title.to_string(),
        };
        let menu = Menu {
            title: "LunarKernel".to_string(),
            subs: vec![sub("acme", "Acme \"OS\""), sub("beta", "Beta")],
        };
        let dirs = [
            "core/hooks",
            "acme/foo",
            "acme/foo/contrib/acme-bar",
            "acme_x/y",
        ];
        let kconfig = generate_kconfig(&menu, &dirs);
        let expected = concat!(
            "menu \"LunarKernel\"\n\n",
            "source \"lunar/core/hooks/Kconfig\"\n",
            "source \"lunar/acme_x/y/Kconfig\"\n",
            "\nmenu \"Acme \\\"OS\\\"\"\n\n",
            "source \"lunar/acme/foo/Kconfig\"\n",
            "source \"lunar/acme/foo/contrib/acme-bar/Kconfig\"\n",
            "\nendmenu\n",
            "\nendmenu\n",
        );
        assert_eq!(kconfig, format!("{GENERATED}\n{expected}"));
        // Without other repositories, or without their sources, the text
        // is that of the main menu alone.
        let main = generate_kconfig(&Menu::new("LunarKernel"), &["core/hooks"]);
        assert_eq!(generate_kconfig(&menu, &["core/hooks"]), main);
    }

    #[test]
    fn features_are_staged_under_their_id() {
        for id in ["core/hooks", "drivers/block/zram/tiered", "lunar_info"] {
            assert_eq!(tree_dir(id), id);
        }
        let macros = Macros::new(&source(), Flavor::Gki, None, "2026.10.1").unwrap();
        assert!(
            generate_kconfig(
                &Menu::new("LunarKernel"),
                &["core/hooks", "fs/f2fs/demo_prio"]
            )
            .contains(
                "source \"lunar/core/hooks/Kconfig\"\nsource \"lunar/fs/f2fs/demo_prio/Kconfig\"\n"
            )
        );
        assert!(
            generate_makefile(&["core/hooks", "fs/f2fs/demo_prio"], &macros)
                .ends_with("obj-y += core/hooks/\nobj-y += fs/f2fs/demo_prio/\n")
        );
        assert_eq!(flat_name("core/info"), "core-info");
        assert_eq!(flat_name("lunar_info"), "lunar_info");
    }

    #[test]
    fn hook_in_prefers_kbuild_and_falls_back_to_the_makefile() {
        let kbuild = "obj-y\t+= init/\nobj-y\t+= kernel/\nobj-y += mm/";
        let makefile = "a := 1\ncore-y\t\t+= kernel/ certs/ \\\n\t\tmm/\nb := 2\n";
        let kconfig = "source \"x\"";
        let hooked = hook_top_level(&TopLevel {
            kbuild: Some(kbuild.to_string()),
            makefile: makefile.to_string(),
            kconfig: kconfig.to_string(),
        })
        .unwrap();
        assert_eq!(hooked.point, HookPoint::Kbuild(4));
        assert_eq!(
            hooked.kbuild.unwrap(),
            format!("{kbuild}\nobj-y\t\t\t+= lunar/\n")
        );
        assert_eq!(hooked.makefile, makefile);
        assert_eq!(hooked.kconfig, "source \"x\"\nsource \"lunar/Kconfig\"\n");

        let hooked = hook_top_level(&TopLevel {
            kbuild: Some("obj-y += init/\n".to_string()),
            makefile: makefile.to_string(),
            kconfig: kconfig.to_string(),
        })
        .unwrap();
        assert_eq!(hooked.point, HookPoint::Makefile(4));
        assert_eq!(
            hooked.makefile,
            "a := 1\ncore-y\t\t+= kernel/ certs/ \\\n\t\tmm/\ncore-y\t\t+= lunar/\nb := 2\n"
        );
        assert!(hooked.kbuild.unwrap().ends_with("init/\n"));
    }

    #[test]
    fn hook_in_fails_on_unknown_layouts() {
        let err = hook_top_level(&TopLevel {
            kbuild: None,
            makefile: "core-y := init/\ndrivers-y += kernel/\n".to_string(),
            kconfig: String::new(),
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("cannot find where to add lunar/"), "{err}");
    }

    #[test]
    fn original_code_is_its_member_vendors() {
        let root = std::env::temp_dir().join(format!("lunar-member-vendor-{}", std::process::id()));
        let dir = root.join("oems/acme/thing");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            root.join("oems/acme/vendor.toml"),
            "schema = 1\nid = \"acme-x\"\nname = \"acme-x\"\nnamespace = \"oems/acme\"\nvisibility = \"public\"\nbranches = [\"*\"]\nrequires = []\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("manifest.toml"),
            "name = \"Thing\"\nauthors = [\"test\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
        )
        .unwrap();
        std::fs::write(dir.join("config.toml"), "[enable]\n").unwrap();
        std::fs::write(dir.join("thing.c"), "int thing;\n").unwrap();
        std::fs::write(
            dir.join("README.md"),
            "# Thing\n\nA member vendor's feature.\n",
        )
        .unwrap();
        let origin = |vendors| {
            let spec =
                load_v2(&dir, "oems/acme/thing", true, vendors, &Default::default()).unwrap();
            spec.v2.modinfo_appends().unwrap()[0].1.clone()
        };
        let tags = "MODULE_INFO(feature, \"oems/acme/thing\");\nMODULE_INFO(origin, \"original/acme-x\");\n";
        let on_disk = origin(Vendors::OnDisk { runtime: None });
        assert!(on_disk.ends_with(tags), "{on_disk}");
        let mut index = crate::build::index::VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[("acme-x", "oems/acme", &[])]);
        let indexed = origin(Vendors::Indexed(&index));
        assert!(indexed.ends_with(tags), "{indexed}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
