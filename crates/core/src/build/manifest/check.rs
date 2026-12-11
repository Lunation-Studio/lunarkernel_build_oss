// SPDX-License-Identifier: Apache-2.0
//! The checks of `lunar vendor check` and of a build's selected features.
//!
//! [`check`] reports the problems of the whole repository or of some of its
//! features: the index's layout, alias and parse problems, every per-feature
//! rule of the three files, the repository-wide symbol table, and the source
//! scans (SPDX headers, unused sources, interfaces missing from `[abi]`,
//! restricted vendor hooks). Kernel symbols are checked against
//! [`KernelSymbols`] when a tree of the target source is available.
//! [`check_selected`] adds the plan-time checks of one build's selection.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use lunar_plugin_api::scan::{CDataSite, ExportItem};
use toml::Value;

use crate::allow;
use crate::build::capability::Capability;
use crate::build::facts::Checked;
use crate::build::feature::{ANY_BRANCH, MANIFEST_FILE};
use crate::build::index::{BUILD_FILE, CONFIG_FILE, IndexedFeature, Target, VendorIndex};
use crate::build::manifest::derive::{self, ParamDeclaration};
use crate::build::manifest::generated;
use crate::build::manifest::legacy;
use crate::build::manifest::manifest::{
    Boot, CrcOverride, KmiFact, Manifest, Origin, OriginKind, Param, ParamType, ParamTypeExt,
    Replaces, module_license, normalize_spdx, spdx_header,
};
use crate::build::manifest::objects::{
    BuildSpec, COMMON_ROOT, Contribute, FFI_NAME, RUST_ROOT, bindings_headers, branch_version,
    contributed_name, contributed_root, ffi_dirs, ffi_problem, staged_root, stem,
};
use crate::build::manifest::options::{
    ConfigOption, Depends, OEM_HOOKS_KEY, OEM_HOOKS_SUFFIX, OptionType, Options, Reference,
    enum_suffix, expr_identifiers, is_key, is_symbol, parse_default, parse_reference,
};
use crate::build::manifest::params;
use crate::build::manifest::render::CONTRIB_DIR;
use crate::build::manifest::{
    ParsedFeature, Subsystem, parse_basis, parse_bindgen, parse_glue, parse_modinfo, parse_params,
};
use crate::build::not_loaded;
use crate::build::problem::{Problem, codes, column_of, line_of};
use crate::config::module_groups;
use crate::config::{FeatureMode, is_feature_id, is_identifier, is_relative_path};
use crate::kmi::abi_surface::{self, NodeExt};
use crate::kmi::crc_pins as crc_golden;
use crate::kmi::kernel_types;
use crate::source::kconfig::KernelSymbols;
use crate::source::version::Date;

/// How kernel symbols are checked.
#[derive(Debug, Clone, Copy)]
pub enum KernelCheck<'a> {
    /// Not at all, and nothing is reported about it (build-time checks).
    Skip,
    /// Not checked for the given reason; features that reference kernel
    /// symbols get an `N-UNCHECKED` note.
    Unchecked(&'a str),
    /// Against the symbols of the target source's tree.
    Symbols(&'a KernelSymbols),
}

#[derive(Debug, Clone, Copy)]
pub struct CheckOptions<'a> {
    /// `[general] generate_modinfo` of `lunar.toml`: enables `E-MODINFO`.
    pub generate_modinfo: bool,
    pub kernel: KernelCheck<'a>,
    /// Scan the sources of every feature for the repository-wide `W-RVH`
    /// count, not only those of the checked features.
    pub repo_wide: bool,
    /// The UTC date that the `[kmi]` facts are checked against.
    pub today: Date,
    /// `lunar.toml [allow] review_after`: when permanent `[kmi]` facts need a
    /// review (`W-ALLOW-REVIEW`); `None` checks no review.
    pub review_after: Option<Date>,
}

#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    /// Problems of the checked features (`feature` set) and of the
    /// repository (`feature` unset), in the order found.
    pub problems: Vec<Problem>,
    /// Every v2 feature of the repository, parsed.
    pub parsed: BTreeMap<String, ParsedFeature>,
    /// Restricted vendor hooks registered by each scanned feature outside its
    /// `not_built` files: feature ID to hook name to registrations.
    pub rvh: BTreeMap<String, BTreeMap<String, Vec<Site>>>,
    /// The references of each checked v2 feature to upper-case (kernel)
    /// symbols: `depends`, `select`, `[preset]` keys and the like.
    pub kernel_refs: BTreeMap<String, Vec<KernelRef>>,
}

/// A reference of a feature to an upper-case symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelRef {
    pub symbol: String,
    /// Where it is used, e.g. `[preset]` or `option foo depends`.
    pub context: String,
    pub file: String,
    pub line: Option<usize>,
    /// Whether the symbol exists in the kernel or the repository; `None`
    /// when kernel symbols are not checked.
    pub found: Option<bool>,
}

/// Where something was found in the sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// Relative to the repository root.
    pub file: String,
    pub line: usize,
    /// The second registration can only supply NULL on the pinned ACK branch.
    pub null_data: bool,
}

impl CheckReport {
    pub fn has_errors(&self) -> bool {
        self.problems.iter().any(Problem::is_error)
    }

    pub fn errors(&self) -> impl Iterator<Item = &Problem> {
        self.problems.iter().filter(|p| p.is_error())
    }
}

/// Whether `text` would break a one-line Kconfig string.
pub(crate) fn has_newline(text: &str) -> bool {
    text.contains(['\n', '\r'])
}

fn valid_bindgen_names(items: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    items.iter().all(|name| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && seen.insert(name)
    })
}

/// Files whose contents the source scans read.
fn is_source(path: &str) -> bool {
    path.ends_with(".c") || path.ends_with(".h") || path.ends_with(".S") || path.ends_with(".rs")
}

/// More features than this under one vendor's `misc/` get an
/// `N-MISC-CROWDED` note: `misc/` holds the few features that fit no
/// category, and a crowded one means a category is missing.
const MISC_LIMIT: usize = 5;

/// `N-MISC-CROWDED`, once per vendor whose `misc/` holds more than
/// [`MISC_LIMIT`] features.
fn misc_crowded(index: &VendorIndex, problems: &mut Vec<Problem>) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for id in index.features.keys() {
        let dir = index
            .vendor_entry_of(id)
            .map_or("", |v| v.manifest.namespace.as_str());
        let rest = match dir {
            "" => Some(id.as_str()),
            dir => id.strip_prefix(dir).and_then(|r| r.strip_prefix('/')),
        };
        if rest.is_some_and(|r| r.starts_with("misc/")) {
            *counts.entry(dir).or_default() += 1;
        }
    }
    for (dir, count) in counts {
        if count > MISC_LIMIT {
            let misc = match dir {
                "" => "misc".to_string(),
                dir => format!("{dir}/misc"),
            };
            problems.push(Problem::new(
                codes::N_MISC_CROWDED,
                None,
                misc.clone(),
                format!("{misc} holds {count} features, more than {MISC_LIMIT}: misc/ is for features that fit no category; move three or more of one kind into a new category"),
            ));
        }
    }
}

/// Whether `path` (relative to a feature) is an export golden,
/// `abi/expected-exports[.<source>].symvers`.
pub(crate) fn is_export_golden(path: &str) -> bool {
    path.strip_prefix("abi/expected-exports")
        .is_some_and(|rest| rest.ends_with(".symvers") && !rest.contains('/'))
}

/// The symbol names an export golden lists (`crc<TAB>name<TAB>module<TAB>kind`
/// lines; `#` starts a comment line).
pub(crate) fn golden_names(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split('\t').nth(1))
}

/// The features of a check whose source facts were not read.
#[derive(Debug, Default)]
pub(super) struct Unreadable {
    ids: BTreeSet<String>,
}

impl Unreadable {
    /// Records that the facts of feature `id` were not read, for the error
    /// `err`; a checked feature (`target`) gets its one problem in
    /// `problems`. Any other error stops the check.
    pub(super) fn add(
        &mut self,
        id: &str,
        err: anyhow::Error,
        target: bool,
        problems: &mut Vec<Problem>,
    ) -> Result<()> {
        if !crate::build::facts::is_unread(&err) {
            return Err(err);
        }
        if self.ids.insert(id.to_string()) && target {
            problems.push(Problem::new(
                codes::E_RUST,
                Some(id),
                id,
                format!("{err:#}"),
            ));
        }
        Ok(())
    }

    /// Whether the facts of feature `id` were not read.
    pub(super) fn has(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

fn under(path: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Checks the features `ids` (all features when `None`) of `index`. The
/// repository-wide rules (symbol table, alias table, `W-RVH` with
/// `repo_wide`) always look at every feature but report only on the checked
/// ones; problems of no feature are reported when the whole repository is
/// checked.
pub fn check(
    index: &VendorIndex,
    ids: Option<&[String]>,
    options: &CheckOptions<'_>,
) -> Result<CheckReport> {
    let is_target = |id: &str| ids.is_none_or(|ids| ids.iter().any(|i| i == id));
    let mut report = CheckReport::default();
    let problems = &mut report.problems;
    for problem in &index.problems {
        let wanted = match &problem.feature {
            Some(feature) => is_target(feature),
            None => ids.is_none(),
        };
        if wanted {
            problems.push(problem.clone());
        }
    }
    let note_ids = ids;
    let kernel = match options.kernel {
        KernelCheck::Symbols(symbols) => Some(symbols),
        _ => None,
    };
    let mut wanted = Vec::new();
    for feature in index.features.values() {
        if is_target(&feature.id) || options.repo_wide {
            wanted.extend(
                feature
                    .paths
                    .iter()
                    // `.inc` files only for the parameter declarations.
                    .filter(|p| (is_source(p) || p.ends_with(".inc")) && !under(p, "patches"))
                    .map(|p| feature.file(p)),
            );
        }
        // Patches are read only for the names of the legacy export list.
        if is_target(&feature.id) {
            wanted.extend(
                feature
                    .paths
                    .iter()
                    .filter(|p| under(p, "patches") && p.ends_with(".patch"))
                    .map(|p| feature.file(p)),
            );
        }
        // The export goldens list what each feature exports; the CRC pin golden what its
        // C sources pin.
        wanted.extend(
            feature
                .paths
                .iter()
                .filter(|p| {
                    is_export_golden(p)
                        || *p == crc_golden::FILE
                        || *p == abi_surface::FILE
                        || *p == kernel_types::FILE
                })
                .map(|p| feature.file(p)),
        );
        if !is_target(&feature.id) && !options.repo_wide {
            wanted.extend(
                feature
                    .paths
                    .iter()
                    .filter(|p| {
                        super::deps::is_import_source(p)
                            || (!under(p, "patches") && (p.ends_with(".c") || p.ends_with(".h")))
                    })
                    .map(|p| feature.file(p)),
            );
        }
    }
    let contents = index.read_files(&wanted)?;
    // The features whose source facts were not read: each has one problem
    // (when checked) and is not checked further on its facts; the others
    // are checked as usual.
    let mut unreadable = Unreadable::default();

    for feature in index.features.values() {
        let mut found = Vec::new();
        let vendor = super::vendor_in(index, &feature.id);
        let mut parsed = match super::parse_for_check(feature, vendor, &mut found) {
            Ok(parsed) => parsed,
            Err(err) => {
                unreadable.add(&feature.id, err, is_target(&feature.id), problems)?;
                // What the other features' relations need of it, without
                // the problems of a definition derived from no facts.
                let parsed = super::parse_without_facts(feature, vendor, &mut Vec::new());
                report.parsed.insert(feature.id.clone(), parsed);
                continue;
            }
        };
        // The object glue and the parameters are derived from the sources,
        // which are read for the checked features only.
        if is_target(&feature.id) || options.repo_wide {
            let read = |path: &str| {
                contents
                    .get(&feature.file(path))
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            };
            let derived = parse_glue(feature, &mut parsed, &mut found, read)
                .and_then(|()| parse_bindgen(feature, &mut parsed, &mut found, read))
                .and_then(|()| parse_params(feature, &mut parsed, &mut found, read))
                .and_then(|()| parse_modinfo(feature, &mut parsed, &mut found, read));
            if let Err(err) = derived {
                unreadable.add(&feature.id, err, is_target(&feature.id), problems)?;
            }
            parse_basis(feature, &mut parsed, &mut found, read);
        }
        if is_target(&feature.id) {
            for problem in found {
                // The index already reported a manifest that is not TOML.
                let duplicate = problem.code == codes::E_PARSE
                    && problems
                        .iter()
                        .any(|p| p.code == codes::E_PARSE && p.file == problem.file);
                if !duplicate {
                    problems.push(problem);
                }
            }
        }
        report.parsed.insert(feature.id.clone(), parsed);
    }
    if ids.is_none() {
        for (dir, text) in &index.subsystems {
            match Subsystem::parse(text) {
                Err((message, offset)) => problems.push(
                    Problem::new(
                        codes::E_PARSE,
                        None,
                        format!("{dir}/subsystem.toml"),
                        message,
                    )
                    .at_line(offset.map(|o| line_of(text, o)))
                    .at_column(offset.map(|o| column_of(text, o))),
                ),
                Ok(subsystem) if subsystem.title.as_deref().is_some_and(has_newline) => problems
                    .push(Problem::new(
                        codes::E_PARSE,
                        None,
                        format!("{dir}/subsystem.toml"),
                        "title must be one line (it becomes a menu prompt)".to_string(),
                    )),
                Ok(_) => {}
            }
        }
    }

    if ids.is_none() {
        misc_crowded(index, problems);
    }

    // The symbols of the repository: the options of every feature, enum
    // values included.
    let mut owners: BTreeMap<&str, Vec<(&str, &str, usize)>> = BTreeMap::new();
    for (id, parsed) in &report.parsed {
        for option in parsed.options.iter().flat_map(|o| &o.list) {
            let mut seen = BTreeSet::new();
            for symbol in option.symbols() {
                if seen.insert(symbol) {
                    owners
                        .entry(symbol)
                        .or_default()
                        .push((id, &option.key, option.line));
                }
            }
        }
    }
    // A symbol of an optional vendor that is not loaded is checked only
    // where that vendor is loaded.
    let known = |symbol: &str| {
        owners.contains_key(symbol)
            || kernel.is_some_and(|k| k.contains(symbol))
            || index.absent_symbol_vendor(symbol).is_some()
    };

    // A hard-dependency cycle is invalid metadata even before selection.
    // Ordering-only cycles depend on which features are selected together.
    let ids: Vec<&str> = report.parsed.keys().map(String::as_str).collect();
    let positions: BTreeMap<&str, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let mut dependencies: Vec<BTreeSet<usize>> = ids
        .iter()
        .map(|id| {
            report.parsed[*id]
                .manifest
                .iter()
                .flat_map(|m| &m.relations.requires)
                .filter_map(|id| positions.get(id.as_str()).copied())
                .collect()
        })
        .collect();
    while let Some(cycle) = crate::build::relations::find_cycle(&dependencies) {
        let chain = cycle
            .iter()
            .map(|&i| ids[i])
            .collect::<Vec<_>>()
            .join(" -> ");
        for i in cycle.into_iter().collect::<BTreeSet<_>>() {
            if is_target(ids[i]) {
                report.problems.push(Problem::new(codes::E_REL, Some(ids[i]), format!("{}/{MANIFEST_FILE}", ids[i]), format!("requires dependency cycle: {chain}; use corequires for peers without ordering")));
            }
            dependencies[i].clear();
        }
    }

    let prefixes = index.symbol_prefixes();
    let enable_owners: BTreeMap<&str, &str> = report
        .parsed
        .iter()
        .filter_map(|(id, parsed)| {
            let enable = parsed.options.as_ref()?.get("enable")?;
            prefixes
                .iter()
                .any(|(prefix, _)| enable.symbol.starts_with(prefix.as_str()))
                .then_some((enable.symbol.as_str(), id.as_str()))
        })
        .collect();
    for (id, parsed) in &report.parsed {
        if !is_target(id) {
            continue;
        }
        let Some(manifest) = &parsed.manifest else {
            continue;
        };
        for option in parsed.options.iter().flat_map(|o| &o.list) {
            let depends = option
                .spec
                .depends
                .iter()
                .chain(option.values.iter().filter_map(|v| v.spec.depends.as_ref()));
            let mut references = BTreeSet::new();
            for dep in depends {
                references.extend(dep.elements().filter_map(|e| match parse_reference(e) {
                    Some(Reference::Symbol(symbol, _)) => Some(symbol),
                    _ => None,
                }));
                references.extend(dep.expr.iter().flat_map(|e| expr_identifiers(e)));
            }
            for symbol in references {
                if let Some(&owner) = enable_owners.get(symbol)
                    && owner != id
                    && !manifest
                        .relations
                        .requires
                        .iter()
                        .chain(&manifest.relations.optional)
                        .chain(&manifest.relations.corequires)
                        .any(|r| r == owner)
                {
                    report.problems.push(Problem::new(
                            codes::W_DEP, Some(id), format!("{id}/{CONFIG_FILE}"),
                            format!("option {} depends on {symbol}, the enable symbol of {owner}, but none of relations.requires, relations.optional or relations.corequires lists {owner}", option.key),
                        ).at_line(Some(option.line)));
                }
            }
        }
    }

    // Each header a feature installs, written or derived, lies in the
    // include directory of the feature's repository.
    if index.parts().len() > 1 {
        let files: BTreeMap<&str, String> = report
            .parsed
            .keys()
            .map(|id| (id.as_str(), format!("{id}/{MANIFEST_FILE}")))
            .collect();
        let mut dests = Vec::new();
        for (id, parsed) in &report.parsed {
            let Some(manifest) = parsed.manifest.as_ref().filter(|_| is_target(id)) else {
                continue;
            };
            for tree_path in manifest.integrate.headers.keys() {
                dests.push(crate::build::compose::HeaderDest {
                    repo: index.repository_of(id),
                    feature: id,
                    file: &files[id.as_str()],
                    tree_path,
                });
            }
        }
        let found = index.header_problems(&dests);
        report.problems.extend(found);
    }

    report.problems.extend(crate::build::manifest::deps::check(
        index,
        &report.parsed,
        &contents,
        &is_target,
        &mut unreadable,
    )?);

    for feature in index.features.values() {
        let unread = unreadable.has(&feature.id);
        if (is_target(&feature.id) || options.repo_wide) && !unread {
            let not_built = report
                .parsed
                .get(&feature.id)
                .and_then(|parsed| parsed.build.as_ref())
                .map_or(&[][..], |build| build.flags.not_built.as_slice());
            match rvh_registrations(feature, &contents) {
                Ok(registrations) => {
                    let hooks = super::hooks::without_not_built(feature, registrations, not_built);
                    if !hooks.is_empty() {
                        report.rvh.insert(feature.id.clone(), hooks);
                    }
                }
                Err(err) => {
                    let target = is_target(&feature.id);
                    unreadable.add(&feature.id, err, target, &mut report.problems)?;
                }
            }
        }
        if !is_target(&feature.id) || unreadable.has(&feature.id) {
            continue;
        }
        let facts = match feature.facts().and_then(|facts| facts.checked()) {
            Ok(facts) => facts,
            Err(err) => {
                unreadable.add(&feature.id, err, true, &mut report.problems)?;
                continue;
            }
        };
        let mut checker = FeatureChecker {
            feature,
            facts,
            index,
            parsed: &report.parsed,
            contents: &contents,
            known: kernel.is_some().then_some(&known as &dyn Fn(&str) -> bool),
            kernel,
            kernel_origin: kernel.map(|k| k.origin.as_str()).unwrap_or_default(),
            generate_modinfo: options.generate_modinfo,
            today: options.today,
            review_after: options.review_after,
            problems: Vec::new(),
            kernel_refs: Vec::new(),
        };
        checker.run(&report.parsed[&feature.id]);
        if let Some(hooks) = report.rvh.get(&feature.id) {
            for (hook, sites) in hooks {
                if sites.len() >= 2 {
                    let first = &sites[0];
                    checker.problems.push(
                        Problem::new(
                            codes::W_RVH,
                            Some(&feature.id),
                            &first.file,
                            format!(
                                "restricted hook android_rvh_{hook} is registered {} times in this feature; a restricted hook takes two callbacks and a second registration of the same function takes the other one",
                                sites.len()
                            ),
                        )
                        .at_line(Some(first.line)),
                    );
                }
            }
        }
        if let KernelCheck::Unchecked(reason) = options.kernel
            && !checker.kernel_refs.is_empty()
        {
            checker.problems.push(Problem::new(
                codes::N_UNCHECKED,
                Some(&feature.id),
                feature.file(CONFIG_FILE),
                format!(
                    "{} reference(s) to kernel symbols were not checked: {reason}",
                    checker.kernel_refs.len()
                ),
            ));
        }
        report
            .kernel_refs
            .insert(feature.id.clone(), std::mem::take(&mut checker.kernel_refs));
        report.problems.extend(checker.problems);
    }

    let mut layout_hosts = BTreeSet::new();
    // The features that stage a Rust crate under each crate name: the Rust
    // contributors (`<last ID segment>_main`) and every `.rs` source of the
    // other features' objects, each a crate root (`main.rs` staged as
    // `<object>_main`). Collected from every feature, before the targets
    // are picked, so that a targeted check sees its peers.
    let mut crates: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (id, parsed) in &report.parsed {
        let Some(build) = &parsed.build else {
            continue;
        };
        if parsed.host().is_some() {
            if build.contributed_rust().is_some() {
                let name = contributed_root(id);
                let name = stem(&name).unwrap_or(&name).to_string();
                crates.entry(name).or_default().push(id);
            }
            continue;
        }
        for object in build.object.iter().map(|o| o.get_ref()) {
            for source in object.all_sources().filter(|s| s.ends_with(".rs")) {
                let staged = staged_root(&object.name, source).unwrap_or_else(|| source.clone());
                let file = staged.rsplit('/').next().unwrap_or(&staged);
                let name = stem(file).unwrap_or(file).to_string();
                crates.entry(name).or_default().push(id);
            }
        }
    }
    for (id, parsed) in &report.parsed {
        if !is_target(id) {
            continue;
        }
        let Some(host) = parsed.host() else {
            continue;
        };
        let Some(target) = report.parsed.get(host) else {
            continue;
        };
        let manifest_file = format!("{id}/{MANIFEST_FILE}");
        if let Some(next) = target.host() {
            report.problems.push(Problem::new(
                codes::E_REL,
                Some(id),
                format!("{id}/{BUILD_FILE}"),
                format!("{id} contributes to {host}, which contributes to {next}; a host does not contribute to another feature"),
            ));
        }
        if let (Some(m), Some(host_manifest)) = (&parsed.manifest, &target.manifest) {
            for mode in &m.support.modes {
                if !host_manifest.support.modes.contains(mode) {
                    report.problems.push(Problem::new(
                        codes::E_MODE,
                        Some(id),
                        &manifest_file,
                        format!(
                            "support.modes has {}, which {host}, the feature it contributes to, does not support",
                            mode.as_str()
                        ),
                    ));
                }
            }
        }
        if let (Some(build), Some(host_build)) = (&parsed.build, &target.build) {
            for entry in build.contribute.iter().map(|e| e.get_ref()) {
                let object = host_build
                    .object
                    .iter()
                    .map(|o| o.get_ref())
                    .find(|o| o.name == entry.object);
                let message = match object {
                    None => format!(
                        "contribute.object {} is not an object of {host}",
                        entry.object
                    ),
                    Some(object) if object.is_single() => format!(
                        "contribute.object {} of {host} is a single-file object; adding sources would make {}.o depend on itself",
                        entry.object, entry.object
                    ),
                    Some(_) => continue,
                };
                report.problems.push(Problem::new(
                    codes::E_SRC,
                    Some(id),
                    format!("{id}/{BUILD_FILE}"),
                    message,
                ));
            }
            let rust = build.contribute.iter().any(|e| e.get_ref().is_rust());
            if rust && !host_build.object.iter().any(|o| o.get_ref().is_rust()) {
                report.problems.push(Problem::new(
                    codes::E_RUST,
                    Some(id),
                    format!("{id}/{BUILD_FILE}"),
                    format!("{id} contributes Rust to {host}, which builds no Rust object; only the Kbuild of a host with Rust links the Rust runtime and compiles Rust in both forms"),
                ));
            }
            if build.contributed_rust().is_some() {
                let name = contributed_name(id);
                if host_build.object_names().any(|object| object == name) {
                    report.problems.push(Problem::new(
                        codes::E_LAYOUT,
                        Some(id),
                        format!("{id}/{BUILD_FILE}"),
                        format!("{host} has an object named {name}, the last segment of {id}; the Rust crate of the contributor is staged as {name}_main.rs, and Kbuild names a crate after its file"),
                    ));
                }
            }
        }
        // Once per host, on its first contributor.
        if !layout_hosts.insert(host) {
            continue;
        }
        if let Some(indexed) = index.features.get(host) {
            for path in indexed.paths.iter().filter(|p| under(p, CONTRIB_DIR)) {
                report.problems.push(Problem::new(
                    codes::E_LAYOUT,
                    Some(id),
                    indexed.file(path),
                    format!("{id} contributes to {host}, and {CONTRIB_DIR}/ of a host is reserved for the staged files of its contributors"),
                ));
            }
        }
    }

    for (name, ids) in &crates {
        let mut ids = ids.clone();
        ids.dedup();
        if ids.len() < 2 {
            continue;
        }
        let contributor = |id: &str| {
            report
                .parsed
                .get(id)
                .is_some_and(|parsed| parsed.host().is_some())
        };
        // Two ordinary features that share a crate name are left alone.
        let Some(first) = ids.iter().copied().find(|id| contributor(id)) else {
            continue;
        };
        for id in ids.iter().filter(|id| is_target(id)) {
            let others: Vec<&str> = ids.iter().copied().filter(|other| other != id).collect();
            let message = if contributor(id) {
                format!(
                    "the Rust crate of contributor {id} is named {name}, as a crate of {}; Kbuild names a crate after its file, and two built-in crates of one name can define the same symbols, so rename one",
                    others.join(", ")
                )
            } else {
                format!(
                    "{id} has a Rust crate named {name}, as Rust contributor {first} has; Kbuild names a crate after its file, and two built-in crates of one name can define the same symbols, so rename one"
                )
            };
            report.problems.push(Problem::new(
                codes::E_LAYOUT,
                Some(id),
                format!("{id}/{BUILD_FILE}"),
                message,
            ));
        }
    }

    for (symbol, list) in &owners {
        for &(id, key, line) in list {
            if !is_target(id) {
                continue;
            }
            let file = format!("{id}/{CONFIG_FILE}");
            let others: Vec<String> = list
                .iter()
                .filter(|(i, k, _)| (*i, *k) != (id, key))
                .map(|(i, k, _)| {
                    if index.vendors.len() > 1 {
                        format!("{i} ({k}, vendor {})", index.vendor_of(i))
                    } else {
                        format!("{i} ({k})")
                    }
                })
                .collect();
            if !others.is_empty() {
                report.problems.push(
                    Problem::new(
                        codes::E_SYM_DUP,
                        Some(id),
                        &file,
                        format!(
                            "symbol {symbol} of option {key} is also defined by {}",
                            others.join(", ")
                        ),
                    )
                    .at_line(Some(line)),
                );
            }
            if let Some(kernel) = kernel.filter(|k| k.contains(symbol)) {
                report.problems.push(
                    Problem::new(
                        codes::E_SYM_DUP,
                        Some(id),
                        &file,
                        format!(
                            "symbol {symbol} of option {key} is also defined by the kernel ({})",
                            kernel.origin
                        ),
                    )
                    .at_line(Some(line)),
                );
            }
        }
    }

    if options.repo_wide {
        report
            .problems
            .extend(super::super::off::notes(index, &report.parsed, note_ids));
        let mut users: BTreeMap<&str, Vec<(&str, &Site)>> = BTreeMap::new();
        // Test fixtures may take the slots on purpose, to see what a
        // registration does when none is left: they do not count.
        for (id, hooks) in report.rvh.iter().filter(|(id, _)| !index.is_test(id)) {
            for (hook, sites) in hooks {
                users.entry(hook).or_default().push((id, &sites[0]));
            }
        }
        for (hook, list) in users {
            if list.len() <= 2 {
                continue;
            }
            let names: Vec<&str> = list.iter().map(|(id, _)| *id).collect();
            for (id, site) in &list {
                if is_target(id) {
                    report.problems.push(
                        Problem::new(
                            codes::W_RVH,
                            Some(id),
                            &site.file,
                            format!(
                                "restricted hook android_rvh_{hook} is registered by {} features of the repository ({}); a restricted hook takes two callbacks",
                                list.len(),
                                names.join(", ")
                            ),
                        )
                        .at_line(Some(site.line)),
                    );
                }
            }
        }
    }
    Ok(report)
}

/// The checks a build runs on its selected features: the per-feature checks
/// of the selected features (kernel symbols skipped), then the plan-time
/// checks of the selection as a whole: `[kmi]` slots claimed twice
/// (`E-KMI`) and restricted hook capacity (`E-RVH`). Active relations are
/// checked after fragments and module arguments are resolved, in `relations`.
/// Selected names the index does not have are left to the resolver.
pub fn check_selected(
    index: &VendorIndex,
    selected: &[String],
    generate_modinfo: bool,
) -> Result<Vec<Problem>> {
    let present: Vec<String> = selected
        .iter()
        .filter(|id| index.features.contains_key(*id))
        .cloned()
        .collect();
    if present.is_empty() {
        return Ok(Vec::new());
    }
    let report = check(
        index,
        Some(&present),
        &CheckOptions {
            generate_modinfo,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: Date::today_utc(),
            review_after: None,
        },
    )?;
    let mut problems: Vec<Problem> = report
        .problems
        .iter()
        .filter(|p| p.feature.as_ref().is_some_and(|f| present.contains(f)))
        .cloned()
        .collect();
    problems.extend(plan_problems(index, &report, selected));
    Ok(problems)
}

/// The plan-time problems of one build's selection.
fn plan_problems(index: &VendorIndex, report: &CheckReport, selected: &[String]) -> Vec<Problem> {
    let mut problems = Vec::new();
    let manifest_of = |id: &str| report.parsed.get(id).and_then(|p| p.manifest.as_ref());
    let mut slots: BTreeMap<&str, &str> = BTreeMap::new();
    for id in selected {
        let Some(manifest) = manifest_of(id) else {
            continue;
        };
        let file = format!("{id}/{MANIFEST_FILE}");
        for slot in &manifest.kmi.slots {
            match slots.get(slot.as_str()) {
                Some(other) if other != id => problems.push(Problem::new(
                    codes::E_KMI,
                    Some(id),
                    &file,
                    format!(
                        "[kmi] slot {slot} is also claimed by {}, which is selected too",
                        index.label(other)
                    ),
                )),
                _ => {
                    slots.insert(slot, id);
                }
            }
        }
    }
    let not_built: BTreeMap<String, Vec<String>> = selected
        .iter()
        .filter_map(|id| {
            let build = report.parsed.get(id)?.build.as_ref()?;
            Some((id.clone(), build.flags.not_built.clone()))
        })
        .collect();
    problems.extend(rvh_problems(&report.rvh, &not_built, selected, |id| {
        index.is_test(id)
    }));
    problems
}

/// `E-RVH`: a restricted vendor hook exceeding the two NULL-data slots in different
/// selected features. Repeats inside one feature are left to `W-RVH`, since
/// a source scan cannot tell exclusive preprocessor branches apart. Files a
/// feature lists in `not_built` (relative to the feature) are not counted,
/// nor are test fixtures (`is_test`), which may take the slots on purpose.
fn rvh_problems(
    rvh: &BTreeMap<String, BTreeMap<String, Vec<Site>>>,
    not_built: &BTreeMap<String, Vec<String>>,
    selected: &[String],
    is_test: impl Fn(&str) -> bool,
) -> Vec<Problem> {
    let mut hooks: BTreeMap<&str, Vec<(&str, &Site)>> = BTreeMap::new();
    for id in selected.iter().filter(|id| !is_test(id)) {
        let skipped = not_built.get(id);
        for (hook, sites) in rvh.get(id).into_iter().flatten() {
            for site in sites {
                let excluded = skipped
                    .is_some_and(|paths| paths.iter().any(|p| site.file == format!("{id}/{p}")));
                if !excluded {
                    hooks.entry(hook).or_default().push((id, site));
                }
            }
        }
    }
    let mut problems = Vec::new();
    for (hook, sites) in hooks {
        let features: BTreeSet<&str> = sites.iter().map(|(id, _)| *id).collect();
        if features.len() < 2 || (sites.len() == 2 && sites.iter().all(|(_, s)| s.null_data)) {
            continue;
        }
        let places: Vec<String> = sites
            .iter()
            .map(|(_, site)| format!("{}:{}", site.file, site.line))
            .collect();
        let (id, first) = sites[0];
        problems.push(
            Problem::new(
                codes::E_RVH,
                Some(id),
                &first.file,
                format!(
                    "restricted hook android_rvh_{hook} is registered by {} selected features ({}); a restricted hook permits at most two registrations and shared registrations must explicitly pass NULL data",
                    features.len(),
                    places.join(", ")
                ),
            )
            .at_line(Some(first.line)),
        );
    }
    problems
}

const CRC_PIN: &str = "ANDROID_KABI_CRC_PIN";

/// One `ANDROID_KABI_CRC_PIN(<symbol>, <crc>)` of a C source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrcPinSite {
    pub(crate) symbol: String,
    /// The CRC as `0x` and eight lowercase hex digits; `None` when the second argument is
    /// not a hex literal (a macro, an expression), which the checks reject.
    pub(crate) crc: Option<String>,
    /// The 1-based line of `ANDROID_KABI_CRC_PIN`.
    pub(crate) line: usize,
    /// Whether a comment says why: the first line above the pin that is not blank, a line of
    /// a preprocessor directive (with its `\`-continued lines), a line of another pin or a
    /// line of a `static_assert`/`_Static_assert`/`BUILD_BUG_ON` statement (see
    /// [`assertion_lines`]) is a comment.
    pub(crate) commented: bool,
}

/// The pins `ANDROID_KABI_CRC_PIN(<symbol>, <crc>)` of the C source `text`. Not pins:
/// comments, string and character literals, preprocessor directives with their
/// `\`-continued lines (the macro's definition, `#ifdef ANDROID_KABI_CRC_PIN`), and the
/// lines of an `#if 0` block up to its `#else`, `#elif` or `#endif`. Other conditionals
/// are not evaluated: a pin on each branch counts on each. A pin that a `#define` wraps
/// is not found, since its symbol is the macro's argument; the pin is written out at
/// each place.
pub(crate) fn crc_pins_in(text: &str) -> Vec<CrcPinSite> {
    if !text.contains(CRC_PIN) {
        return Vec::new();
    }
    let uncommented = blank_comments(text);
    let code = blank_literals(&uncommented);
    let mut out = Vec::new();
    // The lines that a pin, an assertion or a directive spans: a pin or an assertion from
    // its name to its closing parenthesis, a directive with its continued lines.
    // Directives first: an assertion is only one outside them.
    let mut spans = directive_lines(&code);
    spans.extend(assertion_lines(&code, &spans));
    let mut offset = 0;
    // The line continues a directive; the depth of conditionals inside an
    // `#if 0` block.
    let mut continued = false;
    let mut dead = 0usize;
    for (index, line) in code.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        let content = line.trim_end_matches(['\n', '\r']);
        let in_directive = continued || content.trim_start().starts_with('#');
        let was_continued = continued;
        continued = in_directive && content.trim_end().ends_with('\\');
        if was_continued {
            continue;
        }
        if let Some((word, expr)) = directive(content) {
            match word {
                "if" | "ifdef" | "ifndef" if dead > 0 => dead += 1,
                "if" if expr.trim_matches(['(', ')', ' ', '\t']) == "0" => dead = 1,
                "else" | "elif" | "elifdef" | "elifndef" if dead == 1 => dead = 0,
                "endif" if dead > 0 => dead -= 1,
                _ => {}
            }
            continue;
        }
        if dead > 0 {
            continue;
        }
        let mut from = 0;
        while let Some(found) = line[from..].find(CRC_PIN) {
            let at = from + found;
            from = at + CRC_PIN.len();
            let before = line[..at].chars().next_back();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let rest = code[start + from..].trim_start();
            let Some(args) = rest.strip_prefix('(') else {
                continue;
            };
            // The pin spans the lines from its name to its closing parenthesis, also when
            // the parenthesis opens on a later line than the name.
            let open = code.len() - rest.len();
            let close = closing_paren(&code, open);
            let lines = code[start + at..close].matches('\n').count();
            spans.extend(index + 1..=index + 1 + lines);
            let symbol: String = args
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if symbol.is_empty() {
                continue;
            }
            let after = args.trim_start()[symbol.len()..].trim_start();
            let crc = after
                .strip_prefix(',')
                .map(str::trim_start)
                .and_then(|value| {
                    let token: String = value
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    let rest = value[token.len()..].trim_start();
                    let digits = token
                        .strip_prefix("0x")
                        .or_else(|| token.strip_prefix("0X"))?;
                    let crc = u32::from_str_radix(digits, 16).ok()?;
                    rest.starts_with(')').then(|| format!("0x{crc:08x}"))
                });
            out.push(CrcPinSite {
                symbol,
                crc,
                line: index + 1,
                commented: false,
            });
        }
    }
    let originals: Vec<&str> = text.lines().collect();
    let blanked: Vec<&str> = uncommented.lines().collect();
    for site in &mut out {
        site.commented = (1..site.line).rev().find_map(|number| {
            let original = originals.get(number - 1)?.trim();
            let code = blanked.get(number - 1).map_or("", |l| l.trim());
            let skipped = original.is_empty() || spans.contains(&number);
            (!skipped).then_some(code.is_empty())
        }) == Some(true);
    }
    out
}

/// The byte offset of the parenthesis that closes the one at `open` in `code` (comments
/// and literals blanked), or the end of `code` when none does.
fn closing_paren(code: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for (at, byte) in code.bytes().enumerate().skip(open) {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// The 1-based lines of `code` (comments and literals blanked) that preprocessor
/// directives span, each with its `\`-continued lines.
fn directive_lines(code: &str) -> BTreeSet<usize> {
    let mut lines = BTreeSet::new();
    let mut continued = false;
    for (index, line) in code.lines().enumerate() {
        if continued || line.trim_start().starts_with('#') {
            lines.insert(index + 1);
            continued = line.trim_end().ends_with('\\');
        }
    }
    lines
}

/// The 1-based lines of `code` (comments and literals blanked) that the assertions
/// `static_assert`, `_Static_assert` and `BUILD_BUG_ON` span. An assertion starts a
/// line outside the `directives` (after blanks) and spans to its matching closing
/// parenthesis, which `;` and nothing else follows on its line. Anything else that names
/// one (an unmatched parenthesis, code after the `;`) is not an assertion, and so is a
/// boundary above a pin like any other code. The directive lines inside an assertion
/// (a `#define OPEN (` between its lines) are blanked while its parentheses are matched.
fn assertion_lines(code: &str, directives: &BTreeSet<usize>) -> BTreeSet<usize> {
    let masked: String = code
        .split_inclusive('\n')
        .enumerate()
        .map(|(index, line)| {
            if directives.contains(&(index + 1)) {
                line.chars()
                    .map(|c| {
                        if c == '\n' {
                            "\n".to_string()
                        } else {
                            " ".repeat(c.len_utf8())
                        }
                    })
                    .collect()
            } else {
                line.to_string()
            }
        })
        .collect();
    let code = masked.as_str();
    let mut lines = BTreeSet::new();
    let mut offset = 0;
    for (index, line) in code.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        if directives.contains(&(index + 1)) {
            continue;
        }
        let body = line.trim_start();
        let Some(rest) = ["static_assert", "_Static_assert", "BUILD_BUG_ON"]
            .iter()
            .find_map(|word| body.strip_prefix(word))
        else {
            continue;
        };
        if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let after_name = start + line.len() - rest.len();
        let tail = code[after_name..].trim_start();
        if !tail.starts_with('(') {
            continue;
        }
        let close = closing_paren(code, code.len() - tail.len());
        if close == code.len() {
            continue;
        }
        let end = code[close + 1..]
            .find('\n')
            .map_or(code.len(), |at| close + 1 + at);
        if code[close + 1..end].trim() != ";" {
            continue;
        }
        let first = index + 1;
        lines.extend(first..=first + code[start..close].matches('\n').count());
    }
    lines
}

/// The directive name and the rest of a preprocessor line: `("if", "0")`
/// for `#  if 0`.
fn directive(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim_start().strip_prefix('#')?.trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    Some((&rest[..end], rest[end..].trim()))
}

/// `code` (without comments) with the insides of string and character
/// literals replaced by spaces.
fn blank_literals(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars();
    while let Some(c) = chars.next() {
        out.push(c);
        if c != '"' && c != '\'' {
            continue;
        }
        while let Some(next) = chars.next() {
            if next == c || next == '\n' {
                out.push(next);
                break;
            }
            out.push(' ');
            if next == '\\' && chars.next().is_some() {
                out.push(' ');
            }
        }
    }
    out
}

fn is_c_symbol(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `text` with C comments replaced by spaces, keeping line breaks so line
/// numbers stay right. String and character literals are skipped over so a
/// `//` inside them is not taken for a comment. Preprocessor conditionals
/// such as `#if 0` are not evaluated.
fn blank_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                out.push_str("  ");
                chars.next();
                while let Some(&next) = chars.peek() {
                    if next == '\n' {
                        break;
                    }
                    out.push(' ');
                    chars.next();
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                out.push_str("  ");
                chars.next();
                let mut star = false;
                for next in chars.by_ref() {
                    out.push(if next == '\n' { '\n' } else { ' ' });
                    if star && next == '/' {
                        break;
                    }
                    star = next == '*';
                }
            }
            '"' | '\'' => {
                out.push(c);
                while let Some(next) = chars.next() {
                    out.push(next);
                    if next == '\\' {
                        if let Some(escaped) = chars.next() {
                            out.push(escaped);
                        }
                    } else if next == c || next == '\n' {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Restricted registrations in C calls, C bridge macros and Rust declarations.
fn rvh_registrations(
    feature: &IndexedFeature,
    contents: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Vec<Site>>> {
    hook_registrations(feature, contents, true)
}

/// Literal C calls, `LUNAR_RUST_[R]VH[_AS]` macros and Rust hook declarations,
/// outside comments and `patches/`, by hook name without its Android prefix.
/// `contents` holds files relative to the repository root. Native Rust uses
/// NULL C data. A legacy helper, its Rust declaration and an explicit C
/// registration of that helper's static probe in the same C file represent
/// one registration site.
/// Other name-pasting macros and conditional compilation are not evaluated.
/// The macros and Rust declarations come from the source facts of
/// `feature`; an error when they were not read.
pub fn hook_registrations(
    feature: &IndexedFeature,
    contents: &BTreeMap<String, Vec<u8>>,
    restricted: bool,
) -> Result<BTreeMap<String, Vec<Site>>> {
    let call = if restricted {
        "register_trace_android_rvh_"
    } else {
        "register_trace_android_vh_"
    };
    let mut hooks: BTreeMap<String, Vec<Site>> = BTreeMap::new();
    let mut direct_probes = BTreeSet::new();
    for path in &feature.paths {
        if !(path.ends_with(".c") || path.ends_with(".h")) || under(path, "patches") {
            continue;
        }
        let file = feature.file(path);
        let Some(bytes) = contents.get(&file) else {
            continue;
        };
        let text = blank_comments(&String::from_utf8_lossy(bytes));
        let mut from = 0;
        while let Some(found) = text[from..].find(call) {
            let start = from + found;
            from = start + call.len();
            let preceded = text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let rest = &text[from..];
            let name_len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let after = rest[name_len..].trim_start();
            if preceded || name_len == 0 || !after.starts_with('(') {
                continue;
            }
            if let Some(probe) = after
                .strip_prefix('(')
                .and_then(|a| a.split_once(','))
                .map(|(probe, _)| probe.trim())
                && let Some(id) = probe.strip_prefix("lunar_rust_vh_probe_")
            {
                direct_probes.insert((rest[..name_len].to_string(), id.to_string(), file.clone()));
            }
            hooks
                .entry(rest[..name_len].to_string())
                .or_default()
                .push(Site {
                    file: file.clone(),
                    line: line_of(&text, start),
                    null_data: after
                        .strip_prefix('(')
                        .and_then(|a| a.split_once(')'))
                        .and_then(|(a, _)| a.split_once(','))
                        .is_some_and(|(_, data)| matches!(data.trim(), "NULL" | "0")),
                });
        }
    }
    let found = feature.facts()?.hook_sites()?;
    for (hook, sites) in super::hooks::registrations(feature, found, restricted, &direct_probes) {
        hooks.entry(hook).or_default().extend(sites);
    }
    Ok(hooks)
}

/// Source patterns that create an interface, by `[abi]` key.
/// Interface patterns in C and Rust sources for `W-ABI`.
const ABI_PATTERNS: &[(&str, &[&str])] = &[
    (
        "sysfs",
        &[
            "DEVICE_ATTR",
            "__ATTR",
            "kobj_attribute",
            "KObj::new",
            "sysfs!",
            "elevator_attrs!",
        ],
    ),
    ("proc", &["proc_create", "procfs::", "proc!"]),
    ("debugfs", &["debugfs_create_", "debugfs::", "debugfs!"]),
    ("ioctl", &["_IOR(", "_IOW(", "_IOWR("]),
];

/// The kinds of the ABI surface golden that declare an `ABI_PATTERNS` key.
fn surface_kinds(key: &str) -> &'static [&'static str] {
    match key {
        "sysfs" => &["sysfs"],
        "proc" => &["proc"],
        "debugfs" => &["debugfs"],
        "ioctl" => &["ioctl"],
        _ => &[],
    }
}

struct FeatureChecker<'a> {
    feature: &'a IndexedFeature,
    /// The source facts of the feature that the checks read.
    facts: Checked<'a>,
    index: &'a VendorIndex,
    parsed: &'a BTreeMap<String, ParsedFeature>,
    contents: &'a BTreeMap<String, Vec<u8>>,
    /// Whether a symbol exists (kernel, repository); `None` when kernel
    /// symbols are not checked.
    known: Option<&'a dyn Fn(&str) -> bool>,
    kernel: Option<&'a KernelSymbols>,
    kernel_origin: &'a str,
    generate_modinfo: bool,
    today: Date,
    review_after: Option<Date>,
    problems: Vec<Problem>,
    /// References to upper-case symbols seen.
    kernel_refs: Vec<KernelRef>,
}

impl FeatureChecker<'_> {
    fn id(&self) -> &str {
        &self.feature.id
    }

    /// How messages name the item `item` of the Rust runtime
    /// ([`crate::build::rust_runtime::item`]).
    fn runtime_item(&self, item: &str) -> String {
        let krate = self
            .index
            .runtime
            .as_ref()
            .map(crate::build::rust_runtime::Runtime::crate_name);
        crate::build::rust_runtime::item(krate, item)
    }

    /// Records problem `code` at `file` (relative to the feature directory)
    /// and `line`; its level comes from the code's class and the adjustments.
    fn report(&mut self, code: &'static str, file: &str, line: Option<usize>, message: String) {
        let problem = Problem::new(
            code,
            Some(&self.feature.id),
            self.feature.file(file),
            message,
        );
        self.problems.push(problem.at_line(line));
    }

    fn text(&self, file: &str) -> &str {
        self.feature
            .texts
            .get(file)
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// The line of the first `"value"` in `file`, for problems about a
    /// string value.
    fn line_of_str(&self, file: &str, value: &str) -> Option<usize> {
        let text = self.text(file);
        text.find(&format!("\"{value}\""))
            .map(|offset| line_of(text, offset))
    }

    /// The line of the first line of `file` that starts with `key`.
    fn line_of_key(&self, file: &str, key: &str) -> Option<usize> {
        let text = self.text(file);
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim_start();
            if trimmed.starts_with(key)
                && trimmed[key.len()..]
                    .trim_start()
                    .starts_with(['=', ']', ' ', '.'])
            {
                return Some(line_of(text, offset));
            }
            offset += line.len();
        }
        None
    }

    fn has_file(&self, path: &str) -> bool {
        self.feature
            .paths
            .binary_search_by(|p| p.as_str().cmp(path))
            .is_ok()
    }

    fn has_dir(&self, dir: &str) -> bool {
        self.feature.paths.iter().any(|p| under(p, dir))
    }

    fn source_text(&self, path: &str) -> Option<String> {
        self.contents
            .get(&self.feature.file(path))
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }

    /// The layout of the kernel types golden (`E-BINDGEN`); the number of its
    /// rows, 0 without a file.
    fn check_kernel_types(&mut self) -> usize {
        const G: &str = kernel_types::FILE;
        let Some(text) = self.source_text(G) else {
            return 0;
        };
        let (lines, errors) = kernel_types::parse(&text);
        for (line, message) in errors {
            self.report(
                codes::E_BINDGEN,
                G,
                Some(line),
                format!(
                    "{message}; run \"lunar build --bless\" with --vendor-dir and review the diff"
                ),
            );
        }
        lines.len()
    }

    fn run(&mut self, parsed: &ParsedFeature) {
        for name in ["Kconfig", "Makefile", "Kbuild"] {
            if self.has_file(name) {
                self.report(
                    codes::E_LAYOUT,
                    name,
                    None,
                    format!("a v2 feature has no hand-written {name}; it is generated from {CONFIG_FILE} and {BUILD_FILE}"),
                );
            }
        }
        if let Some(options) = &parsed.options {
            self.check_options(options);
        }
        if let Some(manifest) = &parsed.manifest {
            self.check_manifest(manifest, parsed.options.as_ref(), parsed.build.as_ref());
            self.check_ext(manifest, parsed.host());
            self.check_sources(manifest);
            self.check_abi_surface(manifest, parsed.build.as_ref());
        }
        if let Some(build) = &parsed.build {
            self.check_build(build, parsed.options.as_ref(), parsed.manifest.as_ref());
        }
        if let Some(manifest) = &parsed.manifest {
            self.check_params(manifest, parsed.build.as_ref(), &parsed.derived);
            self.check_boot(&manifest.boot);
            self.check_hw_placement(&manifest.boot);
        }
    }

    /// `origin.reference` belongs to original code, one implementation per
    /// entry on one line. Original code is ours: it is based on no one
    /// else's code (`basis`) and has no other author (`vendor`); the
    /// implementations it consulted go in `reference`.
    fn check_original(&mut self, origin: &Origin) {
        const F: &str = MANIFEST_FILE;
        if origin.kind != OriginKind::Original {
            if !origin.reference.is_empty() {
                let line = self.line_of_key(F, "reference");
                self.report(
                    codes::E_ORIGIN,
                    F,
                    line,
                    "origin.reference is only for kind = \"original\"; code taken from elsewhere names its source in basis".to_string(),
                );
            }
            return;
        }
        for key in ["basis", "vendor"] {
            let written = match key {
                "basis" => !origin.basis.is_empty(),
                _ => origin.vendor.is_some(),
            };
            if written {
                let line = self.line_of_key(F, key);
                self.report(
                    codes::E_ORIGIN,
                    F,
                    line,
                    format!("origin.{key} is not for kind = \"original\"; list the implementations it consulted in origin.reference"),
                );
            }
        }
        if origin
            .reference
            .iter()
            .any(|r| r.trim().is_empty() || r.chars().any(char::is_control))
        {
            let line = self.line_of_key(F, "reference");
            self.report(
                codes::E_ORIGIN,
                F,
                line,
                "each origin.reference entry names one implementation on one line".to_string(),
            );
        }
    }

    /// A `task_vendor_area` provider reserves the area with kernel patches,
    /// so every branch it supports has at least one (an empty list, which
    /// otherwise declares that a branch needs none, is not enough). Its
    /// branches are listed by name: a build picks the patches of the
    /// selected branch by name, so `"*"` would let the provider be selected
    /// on a branch it never patches. Builtin support is checked through
    /// [`Capability::requires_builtin`], and a single provider per repository
    /// by the index.
    fn check_task_vendor_area(&mut self, m: &Manifest) {
        const F: &str = MANIFEST_FILE;
        let capability = Capability::TaskVendorArea.as_str();
        let patched = |branch: &str| {
            branch != ANY_BRANCH
                && m.integrate
                    .patches
                    .get(branch)
                    .is_some_and(|list| !list.is_empty())
        };
        let missing: Vec<&str> = m
            .support
            .branches
            .iter()
            .map(String::as_str)
            .filter(|branch| !patched(branch))
            .collect();
        if !missing.is_empty() {
            self.report(
                codes::E_PROV,
                F,
                self.line_of_key(F, capability),
                format!(
                    "{capability} provider has no integrate.patches for branch(es) {}; it reserves the area with a kernel patch on every branch it supports, each listed by name in support.branches",
                    missing.join(", ")
                ),
            );
        }
    }

    /// A driver under `hw/` writes `[boot] binds`, and only a driver there
    /// does.
    fn check_hw_placement(&mut self, boot: &Boot) {
        const F: &str = MANIFEST_FILE;
        let id = self.feature.id.clone();
        match (self.index.hw_dir(&id), &boot.binds) {
            (Some(dir), None) => self.report(
                codes::E_HW_BINDS,
                F,
                None,
                format!("{id} is a hardware driver under {dir}/ but has no [boot] binds; list the device IDs it probes, or write binds = {{ none = \"<reason>\" }}"),
            ),
            (None, Some(binds)) => {
                let line = self.line_at(F, binds.span().start);
                self.report(
                    codes::E_HW_BINDS,
                    F,
                    line,
                    format!("{id} writes [boot] binds outside a hw/ directory; move the driver into the hw/ directory of its vendor, or drop binds if it is not a driver"),
                );
            }
            _ => {}
        }
    }

    /// The line of byte `offset` of `file`.
    fn line_at(&self, file: &str, offset: usize) -> Option<usize> {
        Some(line_of(self.text(file), offset))
    }

    /// `[params]`: names, types, values, the object, and not together with
    /// the old `[abi] module_param`.
    fn check_params(
        &mut self,
        m: &Manifest,
        build: Option<&BuildSpec>,
        derived: &[super::derive::Field],
    ) {
        const F: &str = MANIFEST_FILE;
        if !m.abi.module_param.is_empty() {
            let line = self.line_of_key(F, "module_param");
            if m.params
                .values()
                .all(|param| param.get_ref().implicit.is_some())
            {
                self.report(
                    codes::E_PARAM,
                    F,
                    line,
                    "[abi] module_param is deprecated: remove it; the sources supply the [params] entries, and [params] holds only what they cannot give".into(),
                );
            } else {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    "[abi] module_param and [params] cannot both be written: [params] replaces it"
                        .into(),
                );
            }
        }
        self.check_param_sources(m, build);
        let objects: Vec<&str> = build
            .map(|b| b.object.iter().map(|o| o.get_ref().name.as_str()).collect())
            .unwrap_or_default();
        for (name, param) in &m.params {
            let written_line = self.line_at(F, param.span().start);
            let param = param.get_ref();
            let implicit = param.implicit.is_some();
            let problem = |checker: &mut Self, code, message: String| {
                let (file, line, code) = param
                    .implicit
                    .as_ref()
                    .map_or((F, written_line, code), |(file, line)| {
                        (file.as_str(), Some(*line), codes::E_PARAM)
                    });
                checker.report(code, file, line, format!("params.{name}: {message}"));
            };
            if !crate::config::features::is_param_name(name) {
                problem(
                    self,
                    codes::E_PARSE,
                    if implicit {
                        "give the declaration a C identifier as its parameter name".into()
                    } else {
                        "a parameter name is a C identifier (letters, digits and '_')".into()
                    },
                );
            }
            match (param.kind, &param.values) {
                (None, _) => problem(
                    self,
                    codes::E_PARSE,
                    if implicit {
                        "the sources do not give one type. Write an entry in [params] with type"
                            .into()
                    } else {
                        "give the type: the sources do not declare it with one type (callback parameters, two types or no declaration)".into()
                    },
                ),
                (Some(ParamType::Enum), None) => {
                    problem(self, codes::E_PARSE, "an enum needs its values".into())
                }
                (Some(ParamType::Enum), Some(values)) => {
                    if values.is_empty() {
                        problem(self, codes::E_PARSE, "an enum needs its values".into());
                    }
                    for (index, value) in values.iter().enumerate() {
                        if values[..index].contains(value) {
                            problem(
                                self,
                                codes::E_PARSE,
                                format!("values lists {value:?} twice"),
                            );
                        }
                        if value.is_empty()
                            || value.contains(['"', '\n', '\r'])
                            || value.contains(char::is_whitespace)
                        {
                            problem(
                                self,
                                codes::E_PARSE,
                                format!("value {value:?} must be a word without '\"'"),
                            );
                        }
                    }
                }
                (Some(kind), Some(_)) => problem(
                    self,
                    codes::E_PARSE,
                    format!("values is only for an enum, not a {}", kind.as_str()),
                ),
                (Some(_), None) => {}
            }
            if let (Some(default), Some(kind)) = (&param.default, param.kind) {
                let source_string = kind == ParamType::String
                    && derived.iter().any(|field| {
                        field.origin == super::derive::Origin::Derived
                            && field.key == format!("params.{name}.default")
                    });
                let fits = |value: &Value| source_string || param_value_fits(param, value);
                let ok = match (param.array, default) {
                    (true, Value::Array(items)) => !items.is_empty() && items.iter().all(fits),
                    (true, _) => false,
                    (false, value) => fits(value),
                };
                if !ok {
                    problem(
                        self,
                        codes::E_TYPE,
                        format!(
                            "default {default} does not fit a {}{}{}",
                            kind.as_str(),
                            if param.array { " array" } else { "" },
                            if implicit {
                                ". Fix the source initializer"
                            } else {
                                ""
                            },
                        ),
                    );
                }
            }
            if param.default.is_some() && param.required {
                problem(
                    self,
                    codes::E_PARSE,
                    "a required parameter has no default: the device gives the value".into(),
                );
            }
            match param.perm {
                None => problem(
                    self,
                    codes::E_PARSE,
                    if implicit {
                        "the sources do not give one literal permission. Use an octal literal in the declaration or write perm in [params] when the declarations disagree".into()
                    } else {
                        "give the perm the code declares it with (0 when it is not in sysfs)".into()
                    },
                ),
                Some(perm) if !(0..=0o777).contains(&perm) => problem(
                    self,
                    codes::E_TYPE,
                    format!(
                        "perm {perm} is not a permission (0 to 0o777){}",
                        if implicit {
                            ". Fix the source declaration"
                        } else {
                            ""
                        },
                    ),
                ),
                Some(_) => {}
            }
            match &param.description {
                Some(text) if !text.trim().is_empty() => {}
                _ => problem(
                    self,
                    codes::E_PARSE,
                    if implicit {
                        "add MODULE_PARM_DESC or a Rust parameter description in the source, or write description in [params]".into()
                    } else {
                        "give a description".into()
                    },
                ),
            }
            match &param.object {
                Some(object) if !objects.contains(&object.as_str()) => problem(
                    self,
                    codes::E_REF,
                    format!(
                        "object {object:?} is not an object of {BUILD_FILE} (objects: {})",
                        objects.join(", ")
                    ),
                ),
                None if objects.len() > 1 => problem(
                    self,
                    codes::E_REF,
                    format!(
                        "the feature builds {} objects{}",
                        objects.len(),
                        if implicit {
                            ". Write an entry in [params] with object to name the one with the parameter"
                        } else {
                            "; name the one with the parameter in object"
                        },
                    ),
                ),
                _ => {}
            }
        }
    }

    /// `[params]` against the declarations: an entry no source declares
    /// and a perm, type or array that differs. An entry with
    /// `object` is compared with the declarations in that object's sources
    /// (and in files no object compiles, such as an included `.inc`); an
    /// entry without it with every declaration of its name. A parameter of
    /// the same name in another object is another module's, which
    /// `[params]` (one entry per name) cannot describe.
    fn check_param_sources(&mut self, m: &Manifest, build: Option<&BuildSpec>) {
        const F: &str = MANIFEST_FILE;
        let paths = self.feature.paths.clone();
        let declared: Vec<ParamDeclaration> =
            params::declarations(&paths, build, self.facts.params, self.facts.crates, |p| {
                self.source_text(p)
            });
        // A type or perm the declarations give alike is derived: a written
        // value that differs is E-DERIVED, so it is compared here only when
        // the declarations differ among themselves.
        let decided = |name: &str, object: &Option<String>| {
            let mine: Vec<_> = declared
                .iter()
                .filter(|(_, owner, decl)| {
                    decl.name == name
                        && decl.prefix.is_none()
                        && (owner.is_none() || object.is_none() || owner == object)
                })
                .collect();
            (
                derive::param_kind(&mine).is_some(),
                derive::param_perm(&mine).is_some(),
            )
        };
        let mut compared: Vec<&str> = Vec::new();
        for (path, owner, d) in &declared {
            let Some(param) = m.params.get(&d.name) else {
                continue;
            };
            let (file, line) = if param.get_ref().implicit.is_some() {
                (path.as_str(), Some(d.line))
            } else {
                (F, self.line_at(F, param.span().start))
            };
            let param = param.get_ref();
            if let (Some(object), Some(owner)) = (&param.object, owner)
                && object != owner
            {
                continue;
            }
            compared.push(&d.name);
            let at = format!("{}:{}", self.feature.file(path), d.line);
            if let Some(text) = &d.perm_unread {
                self.report(
                    codes::E_PARAM,
                    file,
                    line,
                    format!(
                        "params.{}: the perm {text} of {at} is not a number, so it cannot be compared: write it as an octal literal",
                        d.name
                    ),
                );
            }
            let (kind_decided, perm_decided) = decided(&d.name, &param.object);
            if let (Some(source), Some(written)) = (d.perm, param.perm)
                && source != written
                && !perm_decided
            {
                self.report(
                    codes::E_PARAM,
                    file,
                    line,
                    format!(
                        "params.{}: perm 0o{written:o}, but {at} declares 0o{source:o}",
                        d.name
                    ),
                );
            }
            if let Some((kind, array)) = d.kind {
                let fits = param.kind.is_none_or(|written| {
                    kind == written || (written == ParamType::Enum && kind != ParamType::Bool)
                });
                if !fits && !kind_decided {
                    self.report(
                        codes::E_PARAM,
                        file,
                        line,
                        format!(
                            "params.{}: type {}, but {at} declares {} ({})",
                            d.name,
                            param.kind.as_ref().map_or("?", ParamTypeExt::as_str),
                            d.written,
                            kind.as_str()
                        ),
                    );
                }
                if array != param.array {
                    self.report(
                        codes::E_PARAM,
                        file,
                        line,
                        format!(
                            "params.{}: array = {}, but {at} declares it with {}{}",
                            d.name,
                            param.array,
                            d.by,
                            if param.implicit.is_some() {
                                ". Write array = true in [params]"
                            } else {
                                ""
                            },
                        ),
                    );
                }
            }
        }
        for (name, param) in &m.params {
            if !compared.contains(&name.as_str()) {
                let line = self.line_at(F, param.span().start);
                self.report(
                    codes::E_PARAM,
                    F,
                    line,
                    format!(
                        "params.{name}: no source declares it (module_param, core_param or {})",
                        self.runtime_item("params!")
                    ),
                );
            }
        }
    }

    /// The shape of `[boot]`.
    fn check_boot(&mut self, boot: &Boot) {
        const F: &str = MANIFEST_FILE;
        for (key, requirement) in &boot.cmdline {
            let line = self.line_at(F, requirement.span().start);
            let requirement = requirement.get_ref();
            if !crate::config::features::is_cmdline_key(key) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("boot.cmdline: {key:?} is not a command line parameter name (letters, digits, '_', '-' and '.')"),
                );
            }
            let written = [
                requirement.min.is_some(),
                requirement.max.is_some(),
                requirement.equals.is_some(),
                requirement.present.is_some(),
            ]
            .into_iter()
            .filter(|w| *w)
            .count();
            if written != 1 {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "boot.cmdline.{key}: write exactly one of min, max, equals and present"
                    ),
                );
            }
            if requirement.present == Some(false) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("boot.cmdline.{key}: present = false is not a requirement; leave the parameter out"),
                );
            }
            if let Some(text) = &requirement.equals
                && text.contains(['"', '\n', '\r'])
            {
                self.report(
                        codes::E_PARSE,
                        F,
                        line,
                        format!("boot.cmdline.{key}: a command line value cannot contain '\"' or a line break"),
                    );
            }
        }
        if let Some(dt) = &boot.dt_compatible {
            let line = self.line_at(F, dt.span().start);
            let dt = dt.get_ref();
            let all: Vec<&String> = dt.all.iter().chain(&dt.any).chain(&dt.not).collect();
            if all.is_empty() {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    "boot.dt_compatible: list compatible strings in all, any or not".into(),
                );
            }
            for (index, value) in all.iter().enumerate() {
                if value.is_empty() || value.contains(|c: char| c.is_whitespace() || c == '"') {
                    self.report(
                        codes::E_PARSE,
                        F,
                        line,
                        format!("boot.dt_compatible: {value:?} is not a compatible string"),
                    );
                }
                if all[..index].contains(value) {
                    self.report(
                        codes::E_PARSE,
                        F,
                        line,
                        format!("boot.dt_compatible lists {value:?} more than once"),
                    );
                }
            }
        }
        for (index, branch) in boot.stock_branches.iter().enumerate() {
            let line = self.line_of_str(F, branch);
            if !is_kmi_branch(branch) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("boot.stock_branches entry {branch:?} is not a KMI branch such as android14-6.1"),
                );
            }
            if boot.stock_branches[..index].contains(branch) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("boot.stock_branches lists {branch:?} more than once"),
                );
            }
        }
        for (index, os) in boot.stock_os.iter().enumerate() {
            let line = self.line_of_str(F, os);
            let ok = os.split_once('/').is_some_and(|(brand, name)| {
                [brand, name].iter().all(|part| {
                    !part.is_empty()
                        && part.chars().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
                        })
                })
            });
            if !ok {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "boot.stock_os entry {os:?} must be <brand>/<os>, such as acme/acmeos2"
                    ),
                );
            }
            if boot.stock_os[..index].contains(os) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("boot.stock_os lists {os:?} more than once"),
                );
            }
        }
        if let Some(binds) = &boot.binds {
            let line = self.line_at(F, binds.span().start);
            let binds = binds.get_ref();
            let listed = binds.buses().iter().any(|(_, ids)| !ids.is_empty());
            match &binds.none {
                Some(_) if listed => self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    "boot.binds: none cannot be written together with of, i2c or spi".into(),
                ),
                Some(reason) if reason.trim().is_empty() || has_newline(reason) => self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    "boot.binds.none: give the reason the feature probes no device, in one line"
                        .into(),
                ),
                None if !listed => self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    "boot.binds: list the probed device IDs in of, i2c or spi, or write none = \"<reason>\"".into(),
                ),
                _ => {}
            }
            for (bus, ids) in binds.buses() {
                for (index, id) in ids.iter().enumerate() {
                    if id.is_empty() || id.contains(|c: char| c.is_whitespace() || c == '"') {
                        self.report(
                            codes::E_PARSE,
                            F,
                            line,
                            format!("boot.binds.{bus}: {id:?} is not a device ID"),
                        );
                    }
                    if ids[..index].contains(id) {
                        self.report(
                            codes::E_PARSE,
                            F,
                            line,
                            format!("boot.binds.{bus} lists {id:?} more than once"),
                        );
                    }
                }
            }
        }
    }

    // manifest.toml

    fn check_manifest(
        &mut self,
        m: &Manifest,
        options: Option<&Options>,
        build: Option<&BuildSpec>,
    ) {
        const F: &str = MANIFEST_FILE;
        if !m.abi.reexports.is_empty() && build.and_then(BuildSpec::host).is_none() {
            self.report(
                codes::E_REL,
                F,
                self.line_of_key(F, "reexports"),
                format!("abi.reexports needs contribute entries in {BUILD_FILE}: only a contributor re-exports its host's symbols"),
            );
        }
        let length = m.name.chars().count();
        if length == 0 || length > 80 || m.name.contains(['"', '\n', '\r']) {
            let line = self.line_of_key(F, "name");
            self.report(
                codes::E_PARSE,
                F,
                line,
                "name must be 1 to 80 characters without '\"' or line breaks (it becomes the MODULE_DESCRIPTION of a C module that writes none)".to_string(),
            );
        }
        for author in m.authors.iter().flatten() {
            if author.contains('"') || author.trim().is_empty() {
                let line = self.line_of_key(F, "authors");
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("author {author:?} must be non-empty and must not contain '\"'"),
                );
            }
        }

        // A C object whose sources state no license gets a generated
        // MODULE_LICENSE, which needs a mapping of the feature's license.
        let generated = self.generate_modinfo
            && build.is_some_and(|b| {
                b.object.iter().any(|o| {
                    let o = o.get_ref();
                    o.appends_modinfo() && o.stated.license.is_none()
                })
            });
        if let Some(spdx) = m.spdx()
            && generated
            && module_license(spdx).is_none()
        {
            let line = self.line_of_str(F, spdx);
            self.report(
                codes::E_LIC,
                F,
                line,
                format!(
                    "the license {spdx:?} has no MODULE_LICENSE mapping for the generated line of a C object; write MODULE_LICENSE in its source or use another expression"
                ),
            );
        }
        for path in m.license.iter().flat_map(|l| l.files.keys()) {
            let exists = match path.strip_suffix('/') {
                Some(dir) => is_relative_path(dir) && self.has_dir(dir),
                None => is_relative_path(path) && self.has_file(path),
            };
            if !exists {
                let line = self.line_of_str(F, path);
                self.report(
                    codes::E_LIC,
                    F,
                    line,
                    format!("license.files entry {path} does not exist in the feature"),
                );
            }
        }

        let origin = &m.origin;
        let vendor_ok = |v: &str| {
            !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        };
        match &origin.vendor {
            Some(vendor) if !vendor_ok(vendor) => {
                let line = self.line_of_key(F, "vendor");
                self.report(
                    codes::E_ORIGIN,
                    F,
                    line,
                    format!("origin.vendor {vendor:?} must be lower-case letters, digits and '_'"),
                );
            }
            None if origin.kind != OriginKind::Original => {
                let line = self.line_of_key(F, "kind");
                self.report(
                    codes::E_ORIGIN,
                    F,
                    line,
                    "origin.vendor is required unless kind is \"original\"".to_string(),
                );
            }
            _ => {}
        }
        if origin.kind != OriginKind::Original
            && (origin.basis.is_empty() || origin.basis.iter().any(|b| b.trim().is_empty()))
        {
            let line = self.line_of_key(F, "kind");
            self.report(
                codes::E_ORIGIN,
                F,
                line,
                "origin.basis must list what the code is based on unless kind is \"original\""
                    .to_string(),
            );
        }
        self.check_original(origin);
        for capability in Capability::ALL {
            if m.provides.contains(capability)
                && capability.requires_builtin()
                && !m.support.modes.contains(&FeatureMode::Builtin)
            {
                self.report(
                    codes::E_PROV,
                    F,
                    self.line_of_key(F, capability.as_str()),
                    format!("{} provider must support builtin mode", capability.as_str()),
                );
            }
        }
        if m.provides.task_vendor_area.is_some() {
            self.check_task_vendor_area(m);
        }
        for path in m
            .test
            .equals
            .keys()
            .filter(|path| m.test.expect.contains_key(*path))
        {
            self.report(
                codes::E_PROV,
                F,
                self.line_of_str(F, path),
                format!("test path {path} has both equals and expect"),
            );
        }
        for path in &m.test.absent {
            if m.test.exists.contains(path)
                || m.test.equals.contains_key(path)
                || m.test.expect.contains_key(path)
            {
                self.report(
                    codes::E_PROV,
                    F,
                    self.line_of_str(F, path),
                    format!("test path {path} is both absent and present"),
                );
            }
        }

        let support = &m.support;
        // Whether a key is written comes from the parsed spans, so that an
        // inline table or a dotted key counts too. Left out and not
        // derivable is reported where it is derived.
        let modes_line = derive::key_line(self.text(F), &["support", "modes"]);
        if support.modes.is_empty() && modes_line.is_some() {
            self.report(
                codes::E_MODE,
                F,
                modes_line,
                "support.modes must not be empty".to_string(),
            );
        }
        for (i, mode) in support.modes.iter().enumerate() {
            if support.modes[..i].contains(mode) {
                self.report(
                    codes::E_MODE,
                    F,
                    modes_line,
                    format!("support.modes lists {mode} more than once"),
                );
            }
        }
        let branches_line = derive::key_line(self.text(F), &["support", "branches"]);
        if support.branches.is_empty() && branches_line.is_some() {
            self.report(
                codes::E_BRANCH,
                F,
                branches_line,
                "support.branches must not be empty (use [\"*\"] for all branches)".to_string(),
            );
        }
        let any_branch = support.branches.iter().any(|b| b == ANY_BRANCH);
        if any_branch && support.branches.len() > 1 {
            self.report(
                codes::E_BRANCH,
                F,
                branches_line,
                "support.branches: \"*\" must be the only entry".to_string(),
            );
        }
        if let Some(vendor) = self.index.vendor_entry_of(self.id())
            && !vendor.manifest.branches.iter().any(|b| b == ANY_BRANCH)
        {
            let outside: Vec<&str> = support
                .branches
                .iter()
                .filter(|b| !vendor.manifest.branches.contains(b))
                .map(String::as_str)
                .collect();
            if !outside.is_empty() {
                self.report(
                    codes::E_BRANCH,
                    F,
                    branches_line,
                    format!(
                        "support.branches lists {} outside the branches of vendor {} ({}); a feature supports a subset of its vendor's branches",
                        outside.join(", "),
                        vendor.id(),
                        vendor.manifest.branches.join(", ")
                    ),
                );
            }
        }
        for (i, branch) in support.branches.iter().enumerate() {
            if branch != ANY_BRANCH && !is_identifier(branch) {
                self.report(
                    codes::E_BRANCH,
                    F,
                    branches_line,
                    format!("support.branches entry {branch:?} is not a branch name"),
                );
            } else if support.branches[..i].contains(branch) {
                self.report(
                    codes::E_BRANCH,
                    F,
                    branches_line,
                    format!("support.branches lists {branch} more than once"),
                );
            }
        }

        if let Some(marker) = &m.unsafe_marker {
            if !crate::plugin::keys::valid_name(&marker.key) {
                let line = self.line_of_str(F, &marker.key);
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "[unsafe] key {:?} is not a key name: lower-case letters, digits and '_', starting with a letter",
                        marker.key
                    ),
                );
            }
            for problem in crate::plugin::keys::effect_problems(&marker.effects) {
                let line = self.line_of_key(F, "effects");
                self.report(codes::E_PARSE, F, line, format!("[unsafe] {problem}"));
            }
        }
        let relations = &m.relations;
        for (what, list) in [
            ("requires", &relations.requires),
            ("optional", &relations.optional),
            ("corequires", &relations.corequires),
            ("after", &relations.after),
            ("conflicts", &relations.conflicts),
        ] {
            for target in list {
                let line = self.line_of_str(F, target);
                if !is_feature_id(target) {
                    self.report(
                        codes::E_REL,
                        F,
                        line,
                        format!("relations.{what} entry {target:?} is not a feature ID"),
                    );
                } else if target == self.id() {
                    self.report(
                        codes::E_REL,
                        F,
                        line,
                        format!("relations.{what} lists the feature itself"),
                    );
                } else if let Target::Absent(vendor) = self.index.target(target) {
                    let own = self.index.vendor_of(self.id());
                    if !self.index.may_depend(own, &vendor.id) {
                        self.report(
                            codes::E_REL,
                            F,
                            line,
                            format!(
                                "relations.{what} entry {target} would belong to vendor {}, which is not loaded and which vendor {own} does not require",
                                vendor.id
                            ),
                        );
                    }
                } else if what != "after" && !self.index.features.contains_key(target) {
                    self.report(
                        codes::E_REL,
                        F,
                        line,
                        format!(
                            "relations.{what} entry {target} is not a feature of the repository"
                        ),
                    );
                } else if matches!(what, "requires" | "corequires" | "after") {
                    let own = self.index.vendor_of(self.id());
                    let theirs = self.index.vendor_of(target);
                    if !self.index.may_depend(own, theirs) {
                        self.report(
                            codes::E_REL,
                            F,
                            line,
                            format!(
                                "relations.{what} entry {target} belongs to vendor {theirs}, which vendor {own} does not require; add vendor {theirs} to requires of vendor {own} (optional when it may be absent), or select it from an oem, device or profile layer"
                            ),
                        );
                    }
                    // A feature marked [unsafe] comes only from its key: a
                    // relation that selects it would turn it on without the
                    // key's suffix, warning and banner.
                    if what != "after"
                        && let Some(marker) = self
                            .parsed
                            .get(target)
                            .and_then(|p| p.manifest.as_ref())
                            .and_then(|m| m.unsafe_marker.as_ref())
                    {
                        let key = &marker.key;
                        self.report(
                            codes::E_UNSAFE_DIRECT,
                            F,
                            line,
                            format!(
                                "relations.{what} entry {target} is marked [unsafe] key = {key:?}: only that unsafe key selects it; use relations.optional or relations.after"
                            ),
                        );
                    }
                }
            }
        }
        if m.preset.contains_key(OEM_HOOKS_KEY) {
            let line = self.line_of_key(F, OEM_HOOKS_KEY);
            self.report(
                codes::E_PARSE,
                F,
                line,
                format!("[preset] {OEM_HOOKS_KEY}: {OEM_HOOKS_KEY} is set only by a contributor's select"),
            );
        }
        self.check_stock(m, build);

        let patches = &m.integrate.patches;
        // The patch lists are the files of patches/<branch>/, so every
        // patch exists; a branch directory must be a supported branch.
        for branch in patches.keys() {
            if !any_branch && !support.branches.contains(branch) {
                self.report(
                    codes::E_BRANCH,
                    F,
                    branches_line,
                    format!("patches/{branch}/ is a branch that support.branches does not list"),
                );
            }
        }
        for (tree_path, source) in &m.integrate.headers {
            if !is_relative_path(tree_path) {
                let line = self.line_of_str(F, tree_path);
                self.report(codes::E_SRC, F, line, format!("integrate.headers key {tree_path:?} must be a relative path inside the kernel tree"));
            }
            if !is_relative_path(source) || !self.has_file(source) {
                let line = self.line_of_str(F, source);
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("header source {source} does not exist in the feature"),
                );
            }
        }

        for (key, value) in &m.integrate.module_group_config {
            let line = Some(line_of(self.text(F), value.span().start));
            if !module_groups::is_config_key(key) {
                self.report(codes::E_TYPE, F, line, format!("integrate.module_group_config key {key:?} must be CONFIG_ followed by upper-case letters, digits and '_'"));
            }
            if let Some(problem) = module_groups::value_problem(value.get_ref()) {
                self.report(
                    codes::E_TYPE,
                    F,
                    line,
                    format!("integrate.module_group_config.{key}: the value {problem}"),
                );
            }
        }

        let text = self.text(F).to_string();
        for (key, value) in m.preset_in_order() {
            let line = Some(line_of(&text, value.span().start));
            self.check_preset(key, value.get_ref(), line, options);
        }

        let slots_line = self.line_of_key(F, "slots");
        for (i, slot) in m.kmi.slots.iter().enumerate() {
            if !is_slot(slot) {
                self.report(
                    codes::E_KMI,
                    F,
                    slots_line,
                    format!("[kmi] slot {slot:?} must look like <struct>.<field>[<index>]"),
                );
            } else if m.kmi.slots[..i].contains(slot) {
                self.report(
                    codes::E_KMI,
                    F,
                    slots_line,
                    format!("[kmi] slot {slot} is listed more than once"),
                );
            }
        }
        for (symbol, entry) in &m.kmi.crc_overrides {
            let line = self.line_of_key(F, symbol);
            if !is_c_symbol(symbol) {
                self.report(
                    codes::E_KMI,
                    F,
                    line,
                    format!("crc_overrides key {symbol:?} is not a symbol name"),
                );
            }
            let (crc, fact) = match entry {
                CrcOverride::Bare(crc) => {
                    self.report(codes::E_KMI, F, line, format!("crc_overrides {symbol} = {crc:?} is the old form; write {symbol} = {{ crc = {crc:?}, reason = \"...\", expires = \"YYYY-MM-DD\" }}, or expires = \"never\" with permanent_reason and reviewed"));
                    continue;
                }
                CrcOverride::Entry { crc, fact } => (crc, fact),
            };
            let digits = crc.strip_prefix("0x").unwrap_or_default();
            if digits.is_empty() || digits.len() > 8 || u32::from_str_radix(digits, 16).is_err() {
                self.report(codes::E_KMI, F, line, format!("crc_overrides value {crc:?} of {symbol} must be a 32-bit hex number like \"0x1a2b3c4d\""));
            }
            self.check_kmi_fact(&format!("[kmi] crc_overrides {symbol}"), fact, line);
        }
    }

    /// The entry fields of a `[kmi]` fact: errors are `E-KMI`, an expired or
    /// overdue one is `W-ALLOW-EXPIRED` or `W-ALLOW-REVIEW`.
    fn check_kmi_fact(&mut self, label: &str, fact: &KmiFact, line: Option<usize>) {
        const F: &str = MANIFEST_FILE;
        match allow::fact(
            &fact.reason,
            &fact.expires,
            fact.permanent_reason.as_deref(),
            fact.reviewed.as_deref(),
            self.today,
        ) {
            Err(errors) => {
                for message in errors {
                    self.report(codes::E_KMI, F, line, format!("{label}: {message}"));
                }
            }
            Ok(fact) => {
                for (code, message) in
                    allow::fact_dates(label, &fact, self.today, self.review_after)
                {
                    self.report(code, F, line, message);
                }
            }
        }
    }

    /// The golden `abi/crc-pins.txt` of the feature: its lines, and what is wrong with the
    /// others as (line, message). `None` without the file.
    fn crc_golden(&self) -> Option<crc_golden::Parsed> {
        self.source_text(crc_golden::FILE)
            .map(|text| crc_golden::parse(&text))
    }

    /// The `ANDROID_KABI_CRC_PIN` sites of the feature's C sources (`sites`, each with its
    /// file) against the golden `abi/crc-pins.txt`: every distinct (symbol, CRC) pair is
    /// one line, every line a pair of the sources (`E-KMI`); each pin is written with a
    /// literal CRC and a comment above it that says why (`E-KMI`); a line reviewed before
    /// `review_after` is `W-ALLOW-REVIEW`.
    fn check_crc_pins(&mut self, sites: &[(String, CrcPinSite)]) {
        const G: &str = crc_golden::FILE;
        const BLESS: &str = "run \"lunar vendor bless\" and review the diff";
        let mut scanned: BTreeMap<crc_golden::Pin, (&str, usize)> = BTreeMap::new();
        for (path, site) in sites {
            let symbol = &site.symbol;
            if !site.commented {
                self.report(
                    codes::E_KMI,
                    path,
                    Some(site.line),
                    format!("ANDROID_KABI_CRC_PIN({symbol}): the pin needs a comment that says why, on the lines above it"),
                );
            }
            match &site.crc {
                Some(crc) => {
                    scanned
                        .entry(crc_golden::Pin {
                            symbol: symbol.clone(),
                            crc: crc.clone(),
                        })
                        .or_insert((path.as_str(), site.line));
                }
                None => self.report(
                    codes::E_KMI,
                    path,
                    Some(site.line),
                    format!("ANDROID_KABI_CRC_PIN({symbol}, ...): write the CRC as a hex literal such as 0x1a2b3c4d, not a macro or an expression"),
                ),
            }
        }
        let Some((golden, errors)) = self.crc_golden() else {
            for (pin, (path, line)) in &scanned {
                self.report(
                    codes::E_KMI,
                    path,
                    Some(*line),
                    format!(
                        "ANDROID_KABI_CRC_PIN({}, {}) is not in {G}; {BLESS}",
                        pin.symbol, pin.crc
                    ),
                );
            }
            return;
        };
        for (line, message) in errors {
            self.report(codes::E_KMI, G, Some(line), format!("{message}; {BLESS}"));
        }
        if scanned.is_empty() && golden.is_empty() {
            self.report(
                codes::E_KMI,
                G,
                None,
                format!("{G} lists no pin and no C source of the feature pins a CRC; {BLESS}"),
            );
        }
        let mut unmatched: Vec<&crc_golden::GoldenLine> = golden
            .iter()
            .filter(|line| !scanned.contains_key(&line.pin))
            .collect();
        for (pin, (path, line)) in &scanned {
            if golden.iter().any(|g| g.pin == *pin) {
                continue;
            }
            let message = match unmatched.iter().position(|g| g.pin.symbol == pin.symbol) {
                Some(at) => {
                    let other = unmatched.remove(at);
                    format!(
                        "ANDROID_KABI_CRC_PIN({}, {}) differs from {G}:{}, which pins {}; {BLESS}",
                        pin.symbol, pin.crc, other.line, other.pin.crc
                    )
                }
                None => format!(
                    "ANDROID_KABI_CRC_PIN({}, {}) is not in {G}; {BLESS}",
                    pin.symbol, pin.crc
                ),
            };
            self.report(codes::E_KMI, path, Some(*line), message);
        }
        for line in unmatched {
            self.report(
                codes::E_KMI,
                G,
                Some(line.line),
                format!(
                    "{} {}: no C source of the feature pins it with ANDROID_KABI_CRC_PIN; {BLESS}",
                    line.pin.symbol, line.pin.crc
                ),
            );
        }
        for line in &golden {
            let label = format!("{G} {} {}", line.pin.symbol, line.pin.crc);
            if line.reviewed > self.today.add_days(1) {
                self.report(
                    codes::E_KMI,
                    G,
                    Some(line.line),
                    format!("{label}: reviewed {} is in the future", line.reviewed),
                );
            }
            if let Some(after) = self.review_after
                && line.reviewed < after
            {
                self.report(
                    codes::W_ALLOW_REVIEW,
                    G,
                    Some(line.line),
                    format!(
                        "{label}: pin last reviewed {}, before review_after {after} in lunar.toml; check that the stock CRC still holds and run \"lunar vendor bless --renew {}\"",
                        line.reviewed,
                        self.feature.id
                    ),
                );
            }
        }
    }

    /// The `[ext]` rules (`E-EXT`).
    fn check_ext(&mut self, m: &Manifest, host: Option<&str>) {
        const F: &str = MANIFEST_FILE;
        let Some(parsed) = m.ext() else {
            return;
        };
        let text = self.text(F);
        let line = text.find("[ext]").map(|offset| line_of(text, offset));
        let ext = match parsed {
            Ok(ext) => ext,
            Err(problems) => {
                for problem in problems {
                    self.report(codes::E_EXT, F, line, problem);
                }
                return;
            }
        };
        // The extension areas are the Rust runtime's: its ext_feature provides them.
        let Some(runtime) = self.index.runtime.as_ref() else {
            self.report(
                codes::E_PROV,
                F,
                line,
                "a feature with [ext] needs the feature that provides the extension areas, which [provides] rust_runtime names (ext_feature), but no feature provides rust_runtime that lunar can read".to_string(),
            );
            return;
        };
        let ext_feature = runtime.declared.ext_feature.clone();
        if self.id() == ext_feature {
            self.report(
                codes::E_EXT,
                F,
                line,
                format!("{ext_feature} provides the extension areas and must not declare [ext]"),
            );
            return;
        }
        if !m.relations.requires.contains(&ext_feature) {
            self.report(
                codes::E_EXT,
                F,
                line,
                format!("a feature with [ext] must list {ext_feature:?} in relations.requires"),
            );
        }
        if let Some(host) = host {
            self.report(
                codes::E_EXT,
                F,
                line,
                format!("a contributing feature must not declare [ext]; its host {host} declares the areas"),
            );
        }
        if ext.has_callbacks() && m.support.modes != [FeatureMode::Builtin] {
            self.report(
                codes::E_EXT,
                F,
                line,
                "[ext] callbacks (fork, exec, free) need support.modes = [\"builtin\"]; module features get their areas zeroed at load time instead".to_string(),
            );
        }
    }

    fn check_preset(
        &mut self,
        key: &str,
        value: &Value,
        line: Option<usize>,
        options: Option<&Options>,
    ) {
        const F: &str = MANIFEST_FILE;
        if is_key(key) {
            let Some(options) = options else { return };
            let Some(option) = options.get(key) else {
                self.report(
                    codes::E_REF,
                    F,
                    line,
                    format!("[preset] {key} is not a key of {CONFIG_FILE}"),
                );
                return;
            };
            if let Err(message) = value_fits(option, value) {
                self.report(codes::E_TYPE, F, line, format!("[preset] {key}: {message}"));
            } else if matches!(value, Value::String(text) if has_newline(text)) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "[preset] {key}: the value must be one line (it becomes a config line)"
                    ),
                );
            }
        } else if is_symbol(key) && !key.starts_with("CONFIG_") {
            if let Some(option) =
                options.and_then(|o| o.list.iter().find(|o| o.symbols().any(|s| s == key)))
            {
                let message = format!(
                    "[preset] {key} is a symbol of this feature (option {}); set it with the lower-case key",
                    option.key
                );
                self.report(codes::E_REF, F, line, message);
                return;
            }
            match value {
                Value::String(text) if has_newline(text) => self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("[preset] {key}: the value must be one line (it becomes a config line)"),
                ),
                Value::String(text) if !text.trim().is_empty() => {}
                _ => self.report(codes::E_TYPE, F, line, format!("[preset] {key}: a kernel symbol takes a non-empty string (\"y\", \"m\", \"n\" or the value's text)")),
            }
            self.kernel_symbol(key, F, line, "[preset]");
        } else {
            self.report(codes::E_REF, F, line, format!("[preset] key {key:?} is neither an option key nor a kernel symbol without CONFIG_"));
        }
    }

    /// A reference to an upper-case symbol: it must exist when symbols are
    /// checked.
    fn kernel_symbol(&mut self, symbol: &str, file: &str, line: Option<usize>, context: &str) {
        self.kernel_refs.push(KernelRef {
            symbol: symbol.to_string(),
            context: context.to_string(),
            file: format!("{}/{file}", self.feature.id),
            line,
            found: self.known.map(|known| known(symbol)),
        });
        if let Some(known) = self.known
            && !known(symbol)
        {
            let message = format!(
                "{context}: kernel symbol {symbol} does not exist in {}",
                self.kernel_origin
            );
            self.report(codes::E_REF, file, line, message);
        }
    }

    // Source scans: SPDX headers, interfaces, hand-written MODULE_* lines.

    fn check_sources(&mut self, m: &Manifest) {
        let files: Vec<(&String, String)> = m
            .license
            .iter()
            .flat_map(|l| &l.files)
            .map(|(path, spdx)| (path, normalize_spdx(spdx)))
            .collect();
        // Without a license (neither written nor derived; deriving it
        // reported why) the headers are not compared.
        let default = m.spdx().map(normalize_spdx);
        let mut abi_hits: BTreeMap<&str, (String, usize, &str)> = BTreeMap::new();
        let mut pins: Vec<(String, CrcPinSite)> = Vec::new();
        let mut listings: Vec<(String, usize, String)> = Vec::new();
        let paths: Vec<String> = self.feature.paths.clone();
        for path in &paths {
            if under(path, "patches") && path.ends_with(".patch") {
                if let Some(text) = self.source_text(path) {
                    self.check_reserved_names(path, &text);
                }
                continue;
            }
            if !is_source(path) || under(path, "patches") {
                continue;
            }
            let Some(text) = self.source_text(path) else {
                continue;
            };
            self.check_reserved_names(path, &legacy::blank_comments(&text));
            if path.ends_with(".c") || path.ends_with(".h") {
                for listing in legacy::listings(&text) {
                    match listing.entry {
                        Ok(entry) => listings.push((path.clone(), listing.line, entry)),
                        Err(why) => self.report(codes::E_LEGACY_GET, path, Some(listing.line), why),
                    }
                }
            }
            match spdx_header(&text) {
                None => self.report(
                    codes::W_SPDX,
                    path,
                    None,
                    "no SPDX-License-Identifier in the first three lines".to_string(),
                ),
                Some((found, line)) => {
                    let expected = files
                        .iter()
                        .filter(|(key, _)| match key.strip_suffix('/') {
                            Some(dir) => under(path, dir),
                            None => *key == path,
                        })
                        .max_by_key(|(key, _)| key.len())
                        .map(|(_, spdx)| spdx.as_str())
                        .or(default.as_deref());
                    if let Some(expected) = expected
                        && normalize_spdx(&found) != expected
                    {
                        self.report(
                            codes::E_LIC,
                            path,
                            Some(line),
                            format!(
                                "SPDX header {found:?} does not match the manifest's {expected:?}"
                            ),
                        );
                    }
                }
            }
            if path.ends_with(".S") {
                continue;
            }
            let rust = path.ends_with(".rs");
            if !rust {
                pins.extend(
                    crc_pins_in(&text)
                        .into_iter()
                        .map(|site| (path.clone(), site)),
                );
            }
            // The Rust sources of the lunar crate implement the wrappers; the features
            // that call them list the nodes. Its C sources are read like any other.
            if rust
                && self
                    .index
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.is_provider(self.id()))
            {
                continue;
            }
            // The plugin reads the comment-blanked Rust sources.
            if rust {
                let found = self.facts.abi.files.iter().find(|f| f.path == *path);
                if !abi_hits.contains_key("ioctl")
                    && let Some(line) = found.and_then(|f| f.ioctl_handler)
                {
                    abi_hits.insert(
                        "ioctl",
                        (path.clone(), line as usize, "a Rust ioctl handler"),
                    );
                }
                for (key, patterns) in ABI_PATTERNS {
                    if abi_hits.contains_key(key) {
                        continue;
                    }
                    let hit = found.and_then(|f| f.patterns.iter().find(|p| p.key == *key));
                    if let Some(hit) = hit
                        && let Some(pattern) = patterns.iter().find(|p| **p == hit.pattern)
                    {
                        abi_hits.insert(key, (path.clone(), hit.line as usize, pattern));
                    }
                }
                continue;
            }
            for (key, patterns) in ABI_PATTERNS {
                if abi_hits.contains_key(key) {
                    continue;
                }
                if let Some((offset, pattern)) = patterns
                    .iter()
                    .filter_map(|p| text.find(p).map(|o| (o, *p)))
                    .min()
                {
                    abi_hits.insert(key, (path.clone(), line_of(&text, offset), pattern));
                }
            }
        }
        self.check_crc_pins(&pins);
        self.check_legacy_listings(m, &listings);
        self.check_kcfi_typeids(m);
        let abi = &m.abi;
        let golden: BTreeSet<String> = self
            .source_text(abi_surface::FILE)
            .map(|text| {
                abi_surface::parse(&text)
                    .0
                    .into_iter()
                    .map(|line| line.node.kind)
                    .collect()
            })
            .unwrap_or_default();
        for (key, (path, line, pattern)) in abi_hits {
            let declared = match key {
                "sysfs" => !abi.sysfs.is_empty(),
                "proc" => !abi.proc.is_empty(),
                "debugfs" => !abi.debugfs.is_empty(),
                "ioctl" => !abi.ioctl.is_empty(),
                _ => false,
            } || surface_kinds(key).iter().any(|kind| golden.contains(*kind));
            if !declared {
                self.report(
                    codes::W_ABI,
                    &path,
                    Some(line),
                    format!(
                        "the sources use {pattern} but {} or [abi] {key} is empty",
                        abi_surface::FILE
                    ),
                );
            }
        }
    }

    /// The ABI surface golden `abi/surface.txt` against the nodes the sources create
    /// ([`abi_surface::scan`]), both ways (`E-ABI`), and the hand-written `[abi]` list:
    /// each entry's leaf name is a string literal of a source or patch of the feature, each
    /// ioctl value a hex literal (`E-ABI`).
    fn check_abi_surface(&mut self, m: &Manifest, build: Option<&BuildSpec>) {
        const G: &str = abi_surface::FILE;
        const BLESS: &str = "run \"lunar vendor bless\" and review the diff";
        let paths = self.feature.paths.clone();
        let sites = abi_surface::scan(
            &paths,
            build,
            self.facts.abi,
            self.facts.params,
            self.facts.crates,
            |p| self.source_text(p),
        );
        let mut scanned: BTreeMap<abi_surface::Node, (String, usize)> = BTreeMap::new();
        for site in sites {
            scanned.entry(site.node).or_insert((site.file, site.line));
        }
        match self.source_text(G) {
            None => {
                if let Some((node, (path, line))) = scanned.iter().next() {
                    self.report(
                        codes::E_ABI,
                        path,
                        Some(*line),
                        format!(
                            "the sources create {} interface nodes, such as {}, and the feature has no {G}; {BLESS}",
                            scanned.len(),
                            node.row().replace('\t', " ")
                        ),
                    );
                }
            }
            Some(text) => {
                let (golden, errors) = abi_surface::parse(&text);
                for (line, message) in errors {
                    self.report(codes::E_ABI, G, Some(line), format!("{message}; {BLESS}"));
                }
                if golden.is_empty() && scanned.is_empty() {
                    self.report(
                        codes::E_ABI,
                        G,
                        None,
                        format!("{G} lists no node and the sources create none; {BLESS}"),
                    );
                }
                let listed: BTreeSet<&abi_surface::Node> =
                    golden.iter().map(|line| &line.node).collect();
                let mut unmatched: Vec<&abi_surface::GoldenLine> = golden
                    .iter()
                    .filter(|line| !scanned.contains_key(&line.node))
                    .collect();
                for (node, (path, line)) in &scanned {
                    if listed.contains(node) {
                        continue;
                    }
                    let same = unmatched
                        .iter()
                        .position(|g| g.node.kind == node.kind && g.node.path == node.path);
                    let message = match same {
                        Some(at) => {
                            let other = unmatched.remove(at);
                            format!(
                                "{} {} {} differs from {G}:{}, which says {}; {BLESS}",
                                node.kind, node.path, node.mode, other.line, other.node.mode
                            )
                        }
                        None => format!(
                            "{} {} {} is not in {G}; {BLESS}",
                            node.kind, node.path, node.mode
                        ),
                    };
                    self.report(codes::E_ABI, path, Some(*line), message);
                }
                for line in unmatched {
                    self.report(
                        codes::E_ABI,
                        G,
                        Some(line.line),
                        format!(
                            "{} {} {}: no source of the feature creates it; {BLESS}",
                            line.node.kind, line.node.path, line.node.mode
                        ),
                    );
                }
            }
        }
        self.check_abi_hand_list(m);
    }

    /// Each hand-written `[abi]` entry that the golden does not cover names a leaf that a
    /// source or patch of the feature writes as a string literal, and each ioctl a value
    /// that it writes as a hex literal (`E-ABI`).
    fn check_abi_hand_list(&mut self, m: &Manifest) {
        const F: &str = MANIFEST_FILE;
        let abi = &m.abi;
        let lists: [(&str, &Vec<String>); 6] = [
            ("sysfs", &abi.sysfs),
            ("proc", &abi.proc),
            ("debugfs", &abi.debugfs),
            ("cgroup", &abi.cgroup),
            ("dev", &abi.dev),
            ("netlink", &abi.netlink),
        ];
        if lists.iter().all(|(_, list)| list.is_empty()) && abi.ioctl.is_empty() {
            return;
        }
        // Comments of sources and removed lines of patches are no evidence.
        let mut literals = BTreeSet::new();
        let mut hex = BTreeSet::new();
        let mut ints = BTreeSet::new();
        for path in self.feature.paths.clone() {
            let read = is_source(&path) || path.ends_with(".inc") || path.ends_with(".patch");
            if !read {
                continue;
            }
            if let Some(text) = self.source_text(&path) {
                let text = abi_surface::evidence(&path, &text);
                literals.extend(abi_surface::string_literals(&text));
                hex.extend(abi_surface::hex_literals(&text));
                ints.extend(abi_surface::int_literals(&text));
            }
        }
        for (kind, list) in lists {
            for entry in list {
                let Some(leaf) = abi_surface::hand_leaf(kind, entry) else {
                    continue;
                };
                // A netlink protocol is named by a string literal or a number.
                let written = if kind == "netlink" {
                    literals.contains(&leaf)
                        || abi_surface::int_literal(&leaf).is_some_and(|n| ints.contains(&n))
                } else {
                    abi_surface::leaf_is_written(&leaf, &literals)
                };
                if !written {
                    let literal = if kind == "netlink" {
                        "string or integer literal"
                    } else {
                        "string literal"
                    };
                    let line = self.line_of_str(F, entry);
                    self.report(
                        codes::E_ABI,
                        F,
                        line,
                        format!(
                            "[abi] {kind} {entry:?}: no source or patch of the feature writes {leaf:?} as a {literal}; correct the entry, or let {} list the node",
                            abi_surface::FILE
                        ),
                    );
                }
            }
        }
        for ioctl in &abi.ioctl {
            let value = abi_surface::hex_literals(&ioctl.value).into_iter().next();
            if !value.is_some_and(|v| hex.contains(&v)) {
                let line = self.line_of_str(F, &ioctl.value);
                self.report(
                    codes::E_ABI,
                    F,
                    line,
                    format!(
                        "[abi] ioctl {}: no source or patch of the feature writes its value {} as a hex literal; correct the entry, or let {} list the command",
                        ioctl.name,
                        ioctl.value,
                        abi_surface::FILE
                    ),
                );
            }
        }
    }

    /// The reserved names of the legacy export list in `code` (a source
    /// with its comments blanked, or a patch).
    fn check_reserved_names(&mut self, path: &str, code: &str) {
        let provider = self
            .index
            .runtime
            .as_ref()
            .map(|runtime| runtime.feature.clone());
        if legacy::is_owner_file(provider.as_deref(), self.id(), path) {
            return;
        }
        let owner = provider.as_deref().unwrap_or("the Rust runtime");
        for (line, name) in legacy::reserved_names(code) {
            self.report(
                codes::E_LEGACY_GET,
                path,
                Some(line),
                format!("{name} names the legacy export list of {owner}; list an export with {} from <lunar/symbol_get.h> instead", legacy::ALLOW_MACRO),
            );
        }
    }

    /// `[abi] legacy_symbol_get` against the listings of the sources, both
    /// ways and counting repeats.
    fn check_legacy_listings(&mut self, m: &Manifest, listings: &[(String, usize, String)]) {
        const F: &str = MANIFEST_FILE;
        let mut declared: BTreeMap<&str, usize> = BTreeMap::new();
        for entry in &m.abi.legacy_symbol_get {
            if !legacy::is_entry(entry) {
                let line = self.line_of_str(F, entry);
                self.report(
                    codes::E_LEGACY_GET,
                    F,
                    line,
                    format!("[abi] legacy_symbol_get entry {entry:?} is not \"<module>:<symbol>\""),
                );
                continue;
            }
            *declared.entry(entry).or_default() += 1;
        }
        let mut found: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
        for (path, line, entry) in listings {
            found.entry(entry).or_default().push((path, *line));
        }
        for (entry, sites) in &found {
            let wanted = declared.get(entry).copied().unwrap_or(0);
            for &(path, line) in sites.iter().skip(wanted) {
                self.report(
                    codes::E_LEGACY_GET,
                    path,
                    Some(line),
                    format!("lists {entry} for the legacy lookup, but [abi] legacy_symbol_get of {F} does not declare it (once per listing)"),
                );
            }
        }
        for (entry, count) in declared {
            let listed = found.get(entry).map_or(0, Vec::len);
            if count > listed {
                let line = self.line_of_str(F, entry);
                self.report(
                    codes::E_LEGACY_GET,
                    F,
                    line,
                    format!("[abi] legacy_symbol_get declares {entry} {count} time(s), but the sources list it {listed} time(s)"),
                );
            }
        }
    }

    /// `[abi] kcfi_typeid`: function names and `0x` with eight lower-case
    /// hex digits.
    fn check_kcfi_typeids(&mut self, m: &Manifest) {
        const F: &str = MANIFEST_FILE;
        for (function, word) in &m.abi.kcfi_typeid {
            let line = self.line_of_key(F, function);
            if !is_c_symbol(function) {
                self.report(
                    codes::E_KMI,
                    F,
                    line,
                    format!("[abi] kcfi_typeid key {function:?} is not a function name"),
                );
            }
            let hex = word.strip_prefix("0x").unwrap_or_default();
            if hex.len() != 8
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                self.report(
                    codes::E_KMI,
                    F,
                    line,
                    format!("[abi] kcfi_typeid {function} = {word:?} is not 0x and eight lower-case hex digits"),
                );
            }
        }
    }

    // config.toml

    fn check_options(&mut self, options: &Options) {
        const F: &str = CONFIG_FILE;
        if options.list.is_empty() {
            self.report(
                codes::E_PARSE,
                F,
                None,
                "config.toml defines no options".to_string(),
            );
        }
        for option in &options.list {
            let line = Some(option.line);
            let key = &option.key;
            let spec = &option.spec;
            if !is_key(key) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("option key {key:?} must match ^[a-z][a-z0-9_]*$"),
                );
            }
            if key == OEM_HOOKS_KEY {
                if options.get("enable").is_none() {
                    self.report(
                        codes::E_PARSE,
                        F,
                        line,
                        format!("{key} needs an enable option; its symbol is the enable symbol with {OEM_HOOKS_SUFFIX}"),
                    );
                }
                if spec.kind != OptionType::Bool || spec.title.is_some() || spec.default.is_some() {
                    self.report(
                        codes::E_PARSE,
                        F,
                        line,
                        format!("{key} must be a bool without title and default; only the features that contribute to this one (a contribute entry naming it as host) select it"),
                    );
                }
            } else if option.symbol.ends_with(OEM_HOOKS_SUFFIX) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "{key}: symbol {} ends in {OEM_HOOKS_SUFFIX}, which is reserved for the {OEM_HOOKS_KEY} option",
                        option.symbol
                    ),
                );
            }
            if spec.title.as_deref().is_some_and(has_newline) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("{key}: title must be one line (it becomes a Kconfig prompt)"),
                );
            }
            if key != "enable" && spec.title.is_some() && spec.description.is_none() {
                self.report(
                    codes::W_DESC,
                    F,
                    line,
                    format!("{key} has a title but no description"),
                );
            }
            if spec
                .description
                .as_deref()
                .is_some_and(|d| d.contains('\t'))
            {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("{key}: description must not contain tabs (it becomes Kconfig help)"),
                );
            }
            if let Some(depends) = &spec.depends {
                self.check_depends(options, depends, line, &format!("{key}.depends"));
            }
            if let Some(select) = &spec.select {
                for target in select.force.iter().chain(&select.suggest) {
                    self.check_select(options, target, line, key);
                }
            }
            self.check_enum(options, option);
            self.check_range(option);
            if let Some(default) = &spec.default {
                self.check_default(options, option, default);
            } else if spec.kind == OptionType::Enum {
                self.report(
                    codes::E_ENUM,
                    F,
                    line,
                    format!("enum {key} needs a default"),
                );
            }
        }
    }

    fn check_depends(
        &mut self,
        options: &Options,
        depends: &Depends,
        line: Option<usize>,
        context: &str,
    ) {
        for element in depends.elements() {
            self.check_reference(options, element, true, line, context);
        }
        if let Some(expr) = &depends.expr {
            if expr.trim().is_empty() {
                self.report(
                    codes::E_PARSE,
                    CONFIG_FILE,
                    line,
                    format!("{context}.expr is empty; remove it or write an expression"),
                );
                return;
            }
            if has_newline(expr) {
                self.report(
                    codes::E_PARSE,
                    CONFIG_FILE,
                    line,
                    format!(
                        "{context}.expr must be one line (it is written into one Kconfig line)"
                    ),
                );
            }
            self.report(
                codes::W_EXPR,
                CONFIG_FILE,
                line,
                format!("{context}.expr is a raw Kconfig expression; use all, any and not where they can express it"),
            );
            for word in expr_identifiers(expr) {
                if matches!(word, "y" | "m" | "n") || word.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                if is_symbol(word) {
                    self.kernel_symbol(word, CONFIG_FILE, line, context);
                } else {
                    self.report(
                        codes::E_REF,
                        CONFIG_FILE,
                        line,
                        format!("{context}.expr: {word} is not a full symbol name; expr takes kernel symbols and this feature's symbols, not keys"),
                    );
                }
            }
        }
    }

    fn check_reference(
        &mut self,
        options: &Options,
        element: &str,
        allow_value: bool,
        line: Option<usize>,
        context: &str,
    ) {
        const F: &str = CONFIG_FILE;
        let Some(reference) = parse_reference(element) else {
            self.report(
                codes::E_REF,
                F,
                line,
                format!("{context}: {element:?} is not key, SYM, key=value or SYM=value"),
            );
            return;
        };
        let value = match reference {
            Reference::Key(_, value) | Reference::Symbol(_, value) => value,
        };
        if value.is_some() && !allow_value {
            self.report(
                codes::E_REF,
                F,
                line,
                format!("{context}: {element} cannot take a value"),
            );
            return;
        }
        match reference {
            Reference::Key(key, value) => {
                let Some(target) = options.get(key) else {
                    self.report(
                        codes::E_REF,
                        F,
                        line,
                        format!("{context}: {key} is not a key of {CONFIG_FILE}"),
                    );
                    return;
                };
                let kind = target.spec.kind;
                let Some(value) = value else {
                    if kind == OptionType::Enum {
                        self.report(codes::E_REF, F, line, format!("{context}: {key} is an enum, which is not true or false; write {key}=<value>"));
                    }
                    return;
                };
                let valid = match kind {
                    OptionType::Enum => target.value(value).is_some(),
                    OptionType::Bool => matches!(value, "y" | "n"),
                    OptionType::Tristate => matches!(value, "y" | "m" | "n"),
                    OptionType::Int => value.parse::<i64>().is_ok(),
                    OptionType::Hex => is_hex(value),
                    OptionType::String => true,
                };
                if !valid {
                    self.report(
                        codes::E_REF,
                        F,
                        line,
                        format!(
                            "{context}: {value:?} is not a value of {} option {key}",
                            kind.as_str()
                        ),
                    );
                }
            }
            Reference::Symbol(symbol, _) => self.kernel_symbol(symbol, F, line, context),
        }
    }

    fn check_select(&mut self, options: &Options, target: &str, line: Option<usize>, key: &str) {
        let context = format!("{key}.select");
        self.check_reference(options, target, false, line, &context);
        match parse_reference(target) {
            Some(Reference::Key(name, None)) => {
                if let Some(option) = options.get(name)
                    && !option.spec.kind.is_boolean()
                {
                    self.report(codes::E_REF, CONFIG_FILE, line, format!("{context}: {name} is a {} option; only bool and tristate options can be selected", option.spec.kind.as_str()));
                }
            }
            Some(Reference::Symbol(symbol, None))
                if self.kernel.is_some_and(|k| k.has_depends(symbol)) =>
            {
                self.report(
                    codes::W_SELECT,
                    CONFIG_FILE,
                    line,
                    format!(
                        "{context}: kernel symbol {symbol} has dependencies, which select ignores"
                    ),
                );
            }
            _ => {}
        }
    }

    fn check_enum(&mut self, options: &Options, option: &ConfigOption) {
        const F: &str = CONFIG_FILE;
        let line = Some(option.line);
        let key = &option.key;
        let spec = &option.spec;
        if spec.kind != OptionType::Enum {
            if spec.values.is_some() {
                self.report(
                    codes::E_ENUM,
                    F,
                    line,
                    format!("{key}: values belong to enum options only"),
                );
            }
            return;
        }
        if spec.title.is_none() {
            self.report(
                codes::E_ENUM,
                F,
                line,
                format!("enum {key} needs a title (the choice prompt)"),
            );
        }
        if option.values.is_empty() {
            self.report(codes::E_ENUM, F, line, format!("enum {key} needs values"));
        }
        let mut suffixes: BTreeMap<String, &str> = BTreeMap::new();
        for value in &option.values {
            if value.spec.title.as_deref().is_some_and(has_newline) {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!(
                        "enum {key}: title of value {:?} must be one line (it becomes a Kconfig prompt)",
                        value.name
                    ),
                );
            }
            let suffix = enum_suffix(&value.name);
            if suffix.is_empty() {
                self.report(
                    codes::E_ENUM,
                    F,
                    line,
                    format!(
                        "enum {key}: value {:?} has no letters or digits for its symbol",
                        value.name
                    ),
                );
            } else if let Some(other) = suffixes.insert(suffix.clone(), &value.name) {
                self.report(codes::E_ENUM, F, line, format!("enum {key}: values {other:?} and {:?} both get the symbol suffix _{suffix}", value.name));
            }
            if let Some(depends) = &value.spec.depends {
                self.check_depends(
                    options,
                    depends,
                    line,
                    &format!("{key}.values.{}.depends", value.name),
                );
            }
        }
    }

    fn check_range(&mut self, option: &ConfigOption) {
        const F: &str = CONFIG_FILE;
        let Some(range) = &option.spec.range else {
            return;
        };
        let line = Some(option.line);
        let key = &option.key;
        let kind = option.spec.kind;
        if !matches!(kind, OptionType::Int | OptionType::Hex) {
            self.report(
                codes::E_TYPE,
                F,
                line,
                format!("{key}: range belongs to int and hex options only"),
            );
            return;
        }
        if range.len() != 2 {
            self.report(
                codes::E_TYPE,
                F,
                line,
                format!("{key}: range must have two elements"),
            );
            return;
        }
        match (number(kind, &range[0]), number(kind, &range[1])) {
            (Some(low), Some(high)) if low <= high => {}
            (Some(_), Some(_)) => self.report(
                codes::E_TYPE,
                F,
                line,
                format!("{key}: range starts above its end"),
            ),
            _ => self.report(
                codes::E_TYPE,
                F,
                line,
                format!(
                    "{key}: range of a {} option takes {}",
                    kind.as_str(),
                    if kind == OptionType::Int {
                        "integers"
                    } else {
                        "\"0x…\" strings"
                    }
                ),
            ),
        }
    }

    fn check_default(&mut self, options: &Options, option: &ConfigOption, default: &Value) {
        const F: &str = CONFIG_FILE;
        let line = Some(option.line);
        let key = &option.key;
        let items = match parse_default(default) {
            Ok(items) => items,
            Err(message) => {
                self.report(codes::E_PARSE, F, line, format!("{key}: {message}"));
                return;
            }
        };
        let last = items.len() - 1;
        for (i, item) in items.iter().enumerate() {
            match &item.condition {
                Some(condition) => {
                    self.check_depends(options, condition, line, &format!("{key}.default.if"))
                }
                None if i != last => self.report(
                    codes::E_TYPE,
                    F,
                    line,
                    format!("{key}: only the last item of a default list may omit if"),
                ),
                None => {}
            }
            if option.spec.kind == OptionType::Enum {
                match &item.value {
                    Value::String(name) if option.value(name).is_none() => {
                        self.report(
                            codes::E_ENUM,
                            F,
                            line,
                            format!("enum {key}: default {name:?} is not one of its values"),
                        );
                    }
                    Value::String(_) => {}
                    other => self.report(
                        codes::E_TYPE,
                        F,
                        line,
                        format!(
                            "enum {key}: default must be a value name, not {}",
                            other.type_str()
                        ),
                    ),
                }
                continue;
            }
            if let Value::String(text) = &item.value
                && option.spec.kind == OptionType::String
                && has_newline(text)
            {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("{key}: a string default must be one line"),
                );
                continue;
            }
            if let Err(message) = value_fits(option, &item.value) {
                self.report(codes::E_TYPE, F, line, format!("{key}: default {message}"));
                continue;
            }
            let kind = option.spec.kind;
            if let (Some(range), Some(value)) = (&option.spec.range, number(kind, &item.value))
                && let [low, high] = range.as_slice()
                && let (Some(low), Some(high)) = (number(kind, low), number(kind, high))
                && (value < low || value > high)
            {
                self.report(
                    codes::E_TYPE,
                    F,
                    line,
                    format!("{key}: default {} is outside the range", item.value),
                );
            }
        }
    }

    // build.toml

    /// The C data exports of a feature with native exports: the
    /// `LUNAR_RUST_EXPORT_VAR*(type, name, ...)` definitions of the C sources of its objects,
    /// each of a type of the sealed set (`bool`, `int`, `uint`, `long`, `ulong`), with a
    /// unique name and listed in the export golden. One pinned to a stock CRC needs a
    /// `c-data-export` entry of the vendor's `allow/`, which only the build reads: its gate
    /// checks that, the compiled definitions, their kABI rules and the final exports. A
    /// feature with object glue or without native exports declares its C data otherwise,
    /// and nothing is checked here.
    fn check_export_c_data(&mut self, build: &BuildSpec) {
        // Patches are not read for their sources.
        let native = self
            .facts
            .native_exports
            .files
            .iter()
            .filter(|file| !file.path.starts_with("patches/"))
            .flat_map(|file| &file.items)
            .any(|item| matches!(item, ExportItem::Native { .. }));
        if build.has_object_glue() || !native {
            return;
        }
        let mut sources: Vec<String> = build
            .object
            .iter()
            .flat_map(|object| object.get_ref().all_sources())
            .filter(|source| source.ends_with(".c"))
            .cloned()
            .collect();
        sources.sort();
        sources.dedup();
        let sites: Vec<(String, CDataSite)> = sources
            .iter()
            .filter_map(|source| {
                self.facts
                    .c_data_sites
                    .files
                    .iter()
                    .find(|file| file.path == *source)
            })
            .flat_map(|file| {
                file.sites
                    .iter()
                    .map(move |site| (file.path.clone(), site.clone()))
            })
            .collect();
        if sites.is_empty() {
            return;
        }
        let goldens: Vec<String> = self
            .feature
            .paths
            .iter()
            .filter(|p| is_export_golden(p))
            .filter_map(|p| self.source_text(p))
            .collect();
        let exported: BTreeSet<&str> = goldens.iter().flat_map(|text| golden_names(text)).collect();
        let mut seen = BTreeSet::new();
        for (source, site) in &sites {
            let name = &site.name;
            let line = Some(site.line as usize);
            if site.size.is_none() {
                self.report(
                    codes::E_RUST,
                    source,
                    line,
                    format!(
                        "LUNAR_RUST_EXPORT_VAR {name}: type {} is none of bool, int, uint, long and ulong",
                        site.ty
                    ),
                );
            }
            if !seen.insert(name.as_str()) {
                self.report(
                    codes::E_RUST,
                    source,
                    line,
                    format!("LUNAR_RUST_EXPORT_VAR {name}: the feature defines it twice"),
                );
            }
            if !exported.contains(name.as_str()) {
                self.report(
                    codes::E_RUST,
                    source,
                    line,
                    format!(
                        "LUNAR_RUST_EXPORT_VAR {name} is missing from the export golden abi/expected-exports.symvers"
                    ),
                );
            }
        }
    }

    /// `E-LAYOUT` for the Rust objects of `build` (`text` is its source):
    /// each has one Rust root named [`RUST_ROOT`], at the feature root when
    /// it is the feature's only Rust object and at `<module>/main.rs` when
    /// there are several, in a module directory named after the object, its
    /// other sources in its module directory or `common/`; a `#[path]` in a
    /// module directory reaches outside it only as `../common/mod.rs` (module
    /// `common`) or `../common/ffi/...`; the root's `lunar::module!` names the
    /// object; no other source or `kbuild_extra` line names the object file
    /// of a root, which the build stages as `<object>_main.rs`.
    fn check_rust_layout(&mut self, build: &BuildSpec, text: &str) {
        const F: &str = BUILD_FILE;
        let rust: Vec<_> = build
            .object
            .iter()
            .filter(|o| o.get_ref().is_rust())
            .collect();
        let modules = rust.len() > 1;
        for spanned in rust {
            let object = spanned.get_ref();
            let name = object.name.as_str();
            let line = Some(line_of(text, spanned.span().start));
            let roots: Vec<&String> = object
                .sources
                .iter()
                .filter(|s| s.ends_with(".rs"))
                .collect();
            let [root] = roots.as_slice() else {
                self.report(
                    codes::E_LAYOUT,
                    F,
                    line,
                    format!("Rust object {name} lists {} Rust sources; list only its root {RUST_ROOT}, which declares the other modules", roots.len()),
                );
                continue;
            };
            let root_line = self.line_of_str(F, root).or(line);
            let dir = match root.rsplit_once('/') {
                Some((dir, file)) if file == RUST_ROOT => Some(dir),
                None if root.as_str() == RUST_ROOT => None,
                _ => {
                    self.report(
                        codes::E_LAYOUT,
                        F,
                        root_line,
                        format!("the Rust root {root} of object {name} must be named {RUST_ROOT}; the build stages it as {name}_main.rs"),
                    );
                    continue;
                }
            };
            self.check_staged_root(build, name, root, root_line);
            match (modules, dir) {
                (false, Some(_)) => self.report(
                    codes::E_LAYOUT,
                    F,
                    root_line,
                    format!("object {name} is the feature's only Rust object; its root is {RUST_ROOT} at the feature root, not {root}"),
                ),
                (true, None) => self.report(
                    codes::E_LAYOUT,
                    F,
                    root_line,
                    format!("the feature has several Rust objects; the root of object {name} is <module>/{RUST_ROOT} in its own module directory, not {root}"),
                ),
                (true, Some(dir))
                    if dir.contains('/') || matches!(dir, "ffi" | "common" | "abi" | "include") =>
                {
                    self.report(
                        codes::E_LAYOUT,
                        F,
                        root_line,
                        format!("the root of object {name} is <module>/{RUST_ROOT} in a module directory directly below the feature, not {root} (ffi/, common/, abi/ and include/ are shared)"),
                    );
                }
                (true, Some(dir)) if dir != name => {
                    self.report(
                        codes::E_LAYOUT,
                        F,
                        root_line,
                        format!("the module directory of object {name} is {name}/, not {dir}/; a module is named after its directory"),
                    );
                }
                (true, Some(dir)) => {
                    let prefix = format!("{dir}/");
                    let common = COMMON_ROOT.rsplit_once('/').map_or("", |(dir, _)| dir);
                    for source in object.all_sources().filter(|s| *s != *root) {
                        if !source.starts_with(&prefix) && !under(source, common) {
                            self.report(
                                codes::E_LAYOUT,
                                F,
                                self.line_of_str(F, source).or(line),
                                format!("source {source} of object {name} lies outside its module directory {prefix}; a module's sources are in its directory (its own FFI boundary {prefix}ffi/ included) or the shared common/"),
                            );
                        }
                    }
                    self.check_module_paths(name, dir);
                }
                (false, None) => {}
            }
            if let Some((module, _)) = super::modinfo::module_name(self.facts.modules, root)
                && module != name
            {
                self.report(
                    codes::E_LAYOUT,
                    root,
                    None,
                    format!(
                        "{} names {module:?}, but this is the root of object {name}; the module name is the object name",
                        self.runtime_item("module!")
                    ),
                );
            }
        }
    }

    /// `E-SRC` for `generated` entries that break its grammar
    /// ([`generated::parse`]), that are, lie inside or hold a file of the
    /// feature directory (the build writes them into the staged copy, never
    /// over a vendor file), and, with a blob directory, for a `kbuild_extra`
    /// that does not bind exactly one `.incbin` macro to it
    /// ([`generated::blob_macros`]).
    fn check_generated(&mut self, build: &BuildSpec) {
        const F: &str = BUILD_FILE;
        let (parsed, problems) = generated::parse(&build.flags.generated);
        for (entry, problem) in problems {
            let line = self.line_of_str(F, &entry);
            self.report(codes::E_SRC, F, line, problem);
        }
        let entries = parsed
            .files
            .iter()
            .map(|f| (f.as_str(), f.as_str()))
            .chain(parsed.blob_dir.iter().map(|d| (d.as_str(), "")));
        let entries: Vec<(String, String)> = entries
            .map(|(body, file)| (body.to_string(), file.to_string()))
            .collect();
        for (body, file) in entries {
            let written = if file.is_empty() {
                format!("{body}/")
            } else {
                file
            };
            let line = self.line_of_str(F, &written);
            let inside = body
                .match_indices('/')
                .map(|(at, _)| &body[..at])
                .find(|prefix| self.has_file(prefix))
                .map(str::to_string);
            if self.has_file(&body) {
                self.report(codes::E_SRC, F, line, format!("generated entry {written} exists in the feature directory; the build tool writes it"));
            } else if let Some(file) = inside {
                self.report(codes::E_SRC, F, line, format!("generated entry {written} lies inside {file}, a file of the feature directory"));
            } else if self.has_dir(&body) {
                self.report(codes::E_SRC, F, line, format!("generated entry {written} holds files of the feature directory; the build tool writes it whole"));
            }
        }
        if let Some(dir) = &parsed.blob_dir {
            let (_, problems) = generated::blob_macros(build, dir);
            let line = self
                .line_of_key(F, "kbuild_extra")
                .or_else(|| self.line_of_str(F, &format!("{dir}/")));
            for problem in problems {
                self.report(codes::E_SRC, F, line, problem);
            }
        }
    }

    /// `E-LAYOUT` when another source of `build`, a generated source or a
    /// `kbuild_extra` line names the object file of the Rust root `root` of
    /// `object`: the build stages the root as [`staged_root`], so a source
    /// with that stem would build the same object file, and a rule or flag
    /// for the unstaged object file would no longer apply.
    fn check_staged_root(
        &mut self,
        build: &BuildSpec,
        object: &str,
        root: &str,
        line: Option<usize>,
    ) {
        const F: &str = BUILD_FILE;
        let Some(staged) = staged_root(object, root) else {
            return;
        };
        let staged_stem = stem(&staged).unwrap_or(&staged).to_string();
        let sources: Vec<String> = build
            .object
            .iter()
            .flat_map(|o| o.get_ref().all_sources())
            .chain(build.flags.generated.iter())
            .filter(|source| *source != root && stem(source) == Some(staged_stem.as_str()))
            .cloned()
            .collect();
        for source in sources {
            self.report(
                codes::E_LAYOUT,
                F,
                self.line_of_str(F, &source).or(line),
                format!("source {source} builds {staged_stem}.o, the object file of the Rust root {root} of object {object}, which the build stages as {staged}; rename the source"),
            );
        }
        let unstaged = format!("{}.o", stem(root).unwrap_or(root));
        let named = |raw: &str| {
            raw.match_indices(&unstaged).any(|(at, _)| {
                let before = raw[..at].chars().next_back();
                let after = raw[at + unstaged.len()..].chars().next();
                matches!(before, None | Some('/' | '_' | ' ' | '\t'))
                    && !after.is_some_and(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
                    })
            })
        };
        let lines: Vec<String> = build
            .flags
            .kbuild_extra
            .iter()
            .flat_map(|extra| extra.lines())
            .filter(|raw| !raw.trim_start().starts_with('#') && named(raw))
            .map(str::to_string)
            .collect();
        for raw in lines {
            self.report(
                codes::E_LAYOUT,
                F,
                self.line_of_str(F, raw.trim()).or(line),
                format!("kbuild_extra line {:?} names {unstaged}, the object file of the Rust root {root} of object {object}; the build stages the root as {staged}, so write {staged_stem}.o", raw.trim()),
            );
        }
    }

    /// `E-LAYOUT` for the `#[path]` attributes of the Rust files of module
    /// directory `dir` (of object `object`): one that leaves `dir` is written
    /// `../common/mod.rs` (for a module named `common`) or
    /// `../common/ffi/<path>`; the root `ffi/` is no module's to share.
    fn check_module_paths(&mut self, object: &str, dir: &str) {
        let prefix = format!("{dir}/");
        let files: Vec<String> = self
            .feature
            .paths
            .iter()
            .filter(|p| p.starts_with(&prefix) && p.ends_with(".rs"))
            .cloned()
            .collect();
        for file in files {
            let Some(found) = self.facts.path_attrs.files.iter().find(|f| f.path == file) else {
                continue;
            };
            // From a deeper file, `../` stays in the module directory.
            let base = file.rsplit_once('/').map_or("", |(d, _)| d);
            for attr in &found.attrs {
                let (line, target, module) =
                    (attr.line as usize, attr.target.as_str(), &attr.module);
                let inside =
                    normalize_relative(base, target).is_some_and(|path| path.starts_with(&prefix));
                let common = COMMON_ROOT.rsplit_once('/').map_or("", |(dir, _)| dir);
                let shared = (target == format!("../{COMMON_ROOT}")
                    && module.as_deref() == Some("common"))
                    || target
                        .strip_prefix("../")
                        .and_then(|t| t.strip_prefix(common)?.strip_prefix('/'))
                        .and_then(|t| t.strip_prefix(FFI_NAME)?.strip_prefix('/'))
                        .is_some_and(|rest| {
                            rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
                        });
                if !inside && !shared {
                    self.report(
                        codes::E_LAYOUT,
                        &file,
                        Some(line),
                        format!("#[path = {target:?}] leaves the module directory {prefix} of object {object}; shared code is reached only as #[path = \"../common/mod.rs\"] mod common; or under ../common/ffi/, and a module's own FFI boundary is {prefix}ffi/, not the root ffi/"),
                    );
                }
            }
        }
    }

    /// The `host` of the `contribute` entries: one feature of the
    /// repository, other than this one, that `relations.requires` lists.
    fn check_host(&mut self, build: &BuildSpec, manifest: Option<&Manifest>) {
        const F: &str = BUILD_FILE;
        let Some(host) = build.host() else {
            return;
        };
        let line = self.line_of_str(F, host);
        for entry in &build.contribute[1..] {
            let other = &entry.get_ref().host;
            if other != host {
                let line = self.line_of_str(F, other);
                self.report(
                    codes::E_REL,
                    F,
                    line,
                    format!("contribute.host {other} differs from {host}, the host of the first entry; a feature contributes to one host"),
                );
            }
        }
        let own = self.index.vendor_of(self.id());
        let absent = match self.index.target(host) {
            Target::Absent(vendor) => Some(vendor),
            _ => None,
        };
        let message = if !is_feature_id(host) {
            Some(format!("contribute.host {host:?} is not a feature ID"))
        } else if host == self.id() {
            Some("contribute.host names the feature itself".to_string())
        } else if let Some(vendor) = absent.filter(|v| !self.index.may_depend(own, &v.id)) {
            Some(format!(
                "contribute.host {host} would belong to vendor {}, which is not loaded and which vendor {own} does not require",
                vendor.id
            ))
        } else if absent.is_none() && !self.index.features.contains_key(host) {
            Some(format!(
                "contribute.host {host} is not a feature of the repository"
            ))
        } else if manifest.is_some_and(|m| !m.relations.requires.iter().any(|r| r == host)) {
            Some(format!(
                "contribute.host {host} must also be listed in relations.requires of {MANIFEST_FILE}"
            ))
        } else {
            None
        };
        if let Some(message) = message {
            self.report(codes::E_REL, F, line, message);
        }
    }

    /// `[stock]`: valid module names, `uses` without repeats or replaced
    /// modules, and `replaces` not written as what `true` or leaving it out
    /// already says.
    fn check_stock(&mut self, m: &Manifest, build: Option<&BuildSpec>) {
        const F: &str = MANIFEST_FILE;
        let own: Vec<&str> = build.iter().flat_map(|b| b.object_names()).collect();
        let replaced = m.stock.replaced(own.iter().copied());
        let line = self.line_of_key(F, "replaces");
        match &m.stock.replaces {
            Some(Replaces::Own(true)) if own.is_empty() => self.report(
                codes::E_REL,
                F,
                line,
                "stock.replaces = true stands for the modules the feature builds, and it builds none; list the stock modules".to_string(),
            ),
            Some(Replaces::Own(false)) => self.report(
                codes::W_REDUNDANT,
                F,
                line,
                "`stock.replaces = false` is the default; remove it".to_string(),
            ),
            Some(Replaces::Names(names)) if names.is_empty() => self.report(
                codes::W_REDUNDANT,
                F,
                line,
                "`stock.replaces = []` is the default; remove it".to_string(),
            ),
            Some(Replaces::Names(names)) if build.is_some() && same_names(names, &own) => {
                self.report(
                    codes::W_REDUNDANT,
                    F,
                    line,
                    format!(
                        "`stock.replaces` lists the modules the feature builds ({}); write `replaces = true`",
                        own.join(", ")
                    ),
                );
            }
            _ => {}
        }
        if let Some(Replaces::Names(names)) = &m.stock.replaces {
            for module in names {
                if !not_loaded::valid_name(module) {
                    let line = self.line_of_str(F, module);
                    self.report(codes::E_REL, F, line, format!("stock.replaces entry {module:?} must consist of letters, digits, '_' and '-'"));
                }
            }
        }
        let uses = &m.stock.uses;
        for (index, module) in uses.iter().enumerate() {
            let line = self.line_of_str(F, module);
            if !not_loaded::valid_name(module) {
                self.report(
                    codes::E_REL,
                    F,
                    line,
                    format!(
                        "stock.uses entry {module:?} must consist of letters, digits, '_' and '-'"
                    ),
                );
            }
            if uses[..index].contains(module) {
                self.report(
                    codes::E_REL,
                    F,
                    line,
                    format!("stock.uses lists {module:?} more than once"),
                );
            }
            if replaced.contains(module) {
                self.report(
                    codes::E_STOCK_PROVIDER,
                    F,
                    line,
                    format!("stock.uses names {module}, which the feature replaces: its exports are gone once the feature is loaded"),
                );
            }
        }
    }

    fn check_build(
        &mut self,
        build: &BuildSpec,
        options: Option<&Options>,
        manifest: Option<&Manifest>,
    ) {
        const F: &str = BUILD_FILE;
        let text = self.text(F).to_string();
        let flags = &build.flags;
        self.check_host(build, manifest);
        if !build.contribute.is_empty() {
            for (what, present) in [
                ("object", !build.object.is_empty()),
                ("subdir", !build.subdir.is_empty()),
                ("[rust]", build.rust.is_some()),
                ("flags.generated", !flags.generated.is_empty()),
                ("flags.kbuild_extra", flags.kbuild_extra.is_some()),
                ("flags.module_kconfig", flags.module_kconfig),
            ] {
                if present {
                    let key = what.rsplit('.').next().unwrap_or(what);
                    self.report(
                        codes::E_PARSE,
                        F,
                        self.line_of_key(F, key),
                        format!("a contributing feature must not have {what}; its sources go into its host's objects"),
                    );
                }
            }
        }
        if flags.module_kconfig
            && !manifest.is_some_and(|m| m.support.modes.contains(&FeatureMode::Module))
        {
            self.report(
                codes::E_MODE,
                F,
                self.line_of_str(F, "module_kconfig"),
                "module_kconfig requires module support".into(),
            );
        }
        for dir in &flags.include_dirs {
            if dir.is_empty()
                || dir.starts_with('/')
                || dir.split('/').any(|s| s == "..")
                || make_unsafe(dir)
                || dir.contains(char::is_whitespace)
            {
                let line = self.line_of_str(F, dir);
                self.report(codes::E_SRC, F, line, format!("include_dirs entry {dir:?} must be a kernel tree path without a leading '/' or '..'"));
            }
        }
        self.check_include_dirs("local_include_dirs", &flags.local_include_dirs);
        self.check_cflags(&flags.cflags);
        for path in &flags.not_built {
            if !is_relative_path(path) || !self.has_file(path) {
                let line = self.line_of_str(F, path);
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("not_built entry {path} does not exist in the feature"),
                );
            }
        }

        self.check_generated(build);
        if let Some(extra) = &flags.kbuild_extra {
            for raw in extra.lines() {
                if !kbuild_extra_line_allowed(raw) {
                    let line = self.line_of_str(F, raw.trim());
                    self.report(codes::E_PARSE, F, line, format!("kbuild_extra line {:?} is not allowed; it takes only comments, per-file AFLAGS_/CFLAGS_/CPPFLAGS_<file>.o := or += lines and $(obj)/<file>: prerequisite rules, and objects are declared with [[object]]", raw.trim()));
                }
            }
        }

        let module = manifest.is_some_and(|m| m.support.modes.contains(&FeatureMode::Module));
        self.check_export_c_data(build);
        let bindgen = build.rust.as_ref().and_then(|rust| rust.bindgen.as_ref());
        let paths = || self.feature.paths.iter().map(String::as_str);
        if let Some(problem) = ffi_problem(
            &ffi_dirs(paths()),
            bindgen.map(|bindgen| bindgen.header.as_str()),
            paths(),
        ) {
            let line = bindgen.and_then(|_| self.line_of_key(F, "bindgen"));
            self.report(codes::E_RUST, F, line, problem);
        }
        if let Some(rust) = &build.rust {
            if !build.object.iter().any(|o| o.get_ref().is_rust()) {
                self.report(
                    codes::E_RUST,
                    F,
                    self.line_of_key(F, "[rust"),
                    "[rust] is present but the feature builds no Rust object".to_string(),
                );
            }
            if let Some(bindgen) = &rust.bindgen {
                if !is_relative_path(&bindgen.header)
                    || !self.has_file(&bindgen.header)
                    || !bindgen.header.ends_with(".h")
                    || make_unsafe(&bindgen.header)
                    || !bindgen
                        .header
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(&c))
                {
                    self.report(
                        codes::E_RUST,
                        F,
                        None,
                        "rust.bindgen.header must name a feature-local C header".to_string(),
                    );
                }
                let mut scanned = BTreeSet::new();
                for pattern in &bindgen.allowlist_file {
                    let headers: Vec<String> = self
                        .feature
                        .paths
                        .iter()
                        .filter(|path| {
                            path.ends_with(".h") && super::bindgen_names::path_glob(pattern, path)
                        })
                        .cloned()
                        .collect();
                    for header in &headers {
                        if !scanned.insert(header.clone()) {
                            continue;
                        }
                        let Some(bytes) = self.contents.get(&self.feature.file(header)) else {
                            continue;
                        };
                        if std::str::from_utf8(bytes).is_err() {
                            self.report(
                                codes::E_SRC,
                                header,
                                None,
                                format!(
                                    "rust.bindgen.allowlist_file header {header} is not UTF-8 text; convert it to UTF-8 or leave it out of allowlist_file"
                                ),
                            );
                        }
                    }
                    if !is_relative_path(pattern) || pattern.contains("..") || headers.is_empty() {
                        let line = self.line_of_str(F, pattern);
                        self.report(
                            codes::E_SRC,
                            F,
                            line,
                            format!("rust.bindgen.allowlist_file entry {pattern:?} matches no header of the feature; write a path relative to the feature directory, `*` and `?` match within one path segment"),
                        );
                    }
                }
                // What bindgen generates comes from the kernel types golden, the written
                // variables and functions and the names in the headers. A feature without
                // any of them yet is valid: the build derives its kernel types, and
                // `lunar build --bless` writes the golden.
                self.check_kernel_types();
                for (key, items) in [("vars", &bindgen.vars), ("functions", &bindgen.functions)] {
                    if !valid_bindgen_names(items) {
                        self.report(
                            codes::E_RUST,
                            F,
                            None,
                            format!("rust.bindgen.{key} must contain unique C identifiers"),
                        );
                    }
                }
            }
        }
        if build
            .rust
            .as_ref()
            .is_none_or(|rust| rust.bindgen.is_none())
            && self.has_file(kernel_types::FILE)
        {
            self.report(
                codes::E_BINDGEN,
                kernel_types::FILE,
                None,
                format!(
                    "the feature has {} but runs no bindgen (bindgen runs only for a feature with Rust sources and ffi/bindings.h); delete the file",
                    kernel_types::FILE
                ),
            );
        }
        let mut names: BTreeSet<&str> = BTreeSet::new();
        let mut used: BTreeMap<&str, &str> = BTreeMap::new();
        for spanned in &build.object {
            let object = spanned.get_ref();
            let line = Some(line_of(&text, spanned.span().start));
            let name = object.name.as_str();
            let simple_name = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            let path_name = name.contains('/')
                && object.is_single()
                && name.split('/').all(|s| {
                    !s.is_empty()
                        && s != "."
                        && !s.contains("..")
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
                });
            if !simple_name && !path_name {
                self.report(
                    codes::E_PARSE,
                    F,
                    line,
                    format!("object name {name:?} must match ^[a-z0-9_]+$ or be a single-file object's relative path with [A-Za-z0-9_.-] components, without '..'"),
                );
            }
            if module && name.contains('/') {
                self.report(
                    codes::E_MODE,
                    F,
                    line,
                    format!("module-mode object {name:?} must not contain '/'"),
                );
            }
            self.check_build_branches(
                object.branches.as_deref(),
                manifest,
                line,
                &format!("object {name}"),
            );
            if let Some(prefix) = &object.symbol_prefix {
                if !prefix.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    || !prefix
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    self.report(
                        codes::E_PREFIX,
                        F,
                        line,
                        format!("symbol_prefix {prefix:?} must match [A-Za-z_][A-Za-z0-9_]*"),
                    );
                }
                if !object.all_sources().all(|s| s.ends_with(".c")) || !object.part.is_empty() {
                    self.report(
                        codes::E_PREFIX,
                        F,
                        line,
                        format!("object {name}: symbol_prefix requires a C object without parts"),
                    );
                }
            }
            if object.is_rust() && object.modinfo_into.is_some() {
                self.report(codes::E_MODINFO, F, line, format!("Rust object {name} writes its own modinfo in module!; do not set modinfo_into"));
            }
            if !names.insert(name) {
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("object {name} is defined more than once"),
                );
            }
            if object.sources.is_empty() {
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("object {name} has no sources"),
                );
            }
            self.check_when(
                options,
                &object.when,
                line,
                &format!("object {name}"),
                module,
            );
            self.check_cflags(&object.cflags);
            self.check_include_dirs("local_include_dirs", &object.local_include_dirs);
            if !object.cflags.is_empty() || !object.local_include_dirs.is_empty() {
                self.check_rust_cflags(object.all_sources(), line, name);
            }
            for part in &object.part {
                self.check_build_branches(
                    part.branches.as_deref(),
                    manifest,
                    line,
                    &format!("a part of object {name}"),
                );
                if part.sources.is_empty() {
                    self.report(
                        codes::E_SRC,
                        F,
                        line,
                        format!("a part of object {name} has no sources"),
                    );
                }
                self.check_when(
                    options,
                    &part.when,
                    line,
                    &format!("a part of object {name}"),
                    module,
                );
                for source in part.sources.iter().filter(|s| s.ends_with(".rs")) {
                    let source_line = self.line_of_str(F, source).or(line);
                    self.report(codes::E_RUST, F, source_line, format!("object {name}: Rust source {source} is in a part; list a Rust object's .rs sources in the object's own sources, so that it is Rust on every branch and configuration"));
                }
                self.check_cflags(&part.cflags);
                self.check_include_dirs("local_include_dirs", &part.local_include_dirs);
                if !part.cflags.is_empty() || !part.local_include_dirs.is_empty() {
                    self.check_rust_cflags(part.sources.iter(), line, name);
                }
            }
            for source in object.all_sources() {
                let source_line = self.line_of_str(F, source).or(line);
                if stem(source).is_none() {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!("source {source} of object {name} must end in .c, .S or .rs"),
                    );
                }
                if flags.generated.contains(source) {
                    // Written by the build tool; checked below.
                } else if !is_relative_path(source) || !self.has_file(source) {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!("source {source} of object {name} does not exist"),
                    );
                }
                if let Some(other) = used.insert(source, name) {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!(
                            "source {source} is used by object {other} and again by object {name}"
                        ),
                    );
                }
                if !object.is_single() && stem(source) == Some(name) {
                    self.report(codes::E_SRC, F, source_line, format!("composite object {name} must not contain {source}: Kbuild would make {name}.o depend on itself"));
                }
            }
            if let Some(into) = &object.modinfo_into
                && !object.sources.contains(into)
            {
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("modinfo_into {into} of object {name} is not one of its sources"),
                );
            }
            if self.generate_modinfo && object.appends_modinfo() {
                let into = object.modinfo_into.as_ref().or(object.sources.first());
                if let Some(into) = into {
                    self.check_modinfo_macros(into, name);
                }
            }
        }
        self.check_rust_layout(build, &text);
        for spanned in &build.subdir {
            let subdir = spanned.get_ref();
            let line = Some(line_of(&text, spanned.span().start));
            let path = subdir.path.trim_end_matches('/');
            let has_makefile = ["Makefile", "Kbuild"]
                .iter()
                .any(|f| self.has_file(&format!("{path}/{f}")));
            if !is_relative_path(path) || !has_makefile {
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("subdir {} has no Makefile or Kbuild", subdir.path),
                );
            }
            self.check_when(
                options,
                &subdir.when,
                line,
                &format!("subdir {}", subdir.path),
                false,
            );
        }

        let mut rust_entries = 0;
        for spanned in &build.contribute {
            let entry = spanned.get_ref();
            let line = Some(line_of(&text, spanned.span().start));
            let what = format!("contribution to object {}", entry.object);
            self.check_build_branches(entry.branches.as_deref(), manifest, line, &what);
            if entry.sources.is_empty() {
                self.report(codes::E_SRC, F, line, format!("{what} has no sources"));
            }
            self.check_when(options, &entry.when, line, &what, module);
            self.check_cflags(&entry.cflags);
            self.check_include_dirs("local_include_dirs", &entry.local_include_dirs);
            self.check_include_dirs("host_include_dirs", &entry.host_include_dirs);
            if entry.is_rust() {
                rust_entries += 1;
                self.check_contributed_rust(entry, line, &what, rust_entries);
            } else if entry.glue {
                self.report(codes::E_RUST, F, line, format!("{what}: glue = true needs the Rust entry, whose sources are exactly [\"{RUST_ROOT}\"]; a C entry has no glue"));
            }
            for source in &entry.sources {
                let source_line = self.line_of_str(F, source).or(line);
                if source.ends_with(".rs") {
                    // Its layout is checked with the entry.
                    if !is_relative_path(source) || !self.has_file(source) {
                        self.report(
                            codes::E_SRC,
                            F,
                            source_line,
                            format!("{what}: source {source} does not exist"),
                        );
                    }
                } else if !source.ends_with(".c") && !source.ends_with(".S") {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!("{what}: source {source} must end in .c or .S, or be the Rust root {RUST_ROOT}"),
                    );
                } else if !is_relative_path(source) || !self.has_file(source) {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!("{what}: source {source} does not exist"),
                    );
                }
                if used.insert(source, &entry.object).is_some() {
                    self.report(
                        codes::E_SRC,
                        F,
                        source_line,
                        format!("source {source} is contributed more than once"),
                    );
                }
                // The crate's module information is read from its facts.
                if !source.ends_with(".rs") {
                    self.check_contributed_modinfo(source);
                }
            }
        }
        if let Some(entry) = build.contributed_rust() {
            self.check_contributed_crate(build, entry, &text);
        }

        let mut excluded: Vec<String> = vec!["patches".to_string(), "include".to_string()];
        excluded.extend(
            build
                .subdir
                .iter()
                .map(|s| s.get_ref().path.trim_end_matches('/').to_string()),
        );
        let paths = self.feature.paths.clone();
        for path in &paths {
            if !path.ends_with(".c") || excluded.iter().any(|d| under(path, d)) {
                continue;
            }
            if !used.contains_key(path.as_str()) && !flags.not_built.contains(path) {
                self.report(
                    codes::W_SRC,
                    path,
                    None,
                    format!("{path} is not a source of any object; list it in [flags] not_built if it is not built (another source includes it, or it is built outside Kbuild)"),
                );
            }
        }
        // not_built says that a file is not compiled as an object source; a
        // listed file that an object compiles is a contradiction.
        for path in &flags.not_built {
            if let Some(object) = used.get(path.as_str()) {
                let line = self.line_of_str(F, path);
                self.report(
                    codes::E_SRC,
                    F,
                    line,
                    format!("not_built entry {path} is a source of object {object}; remove it from not_built"),
                );
            }
        }
    }

    fn check_rust_cflags<'s>(
        &mut self,
        sources: impl Iterator<Item = &'s String>,
        line: Option<usize>,
        name: &str,
    ) {
        for source in sources.filter(|s| s.ends_with(".rs")) {
            self.report(codes::E_RUST, BUILD_FILE, line, format!("object {name}: per-file cflags/local_include_dirs apply to Rust source {source}; CFLAGS_ does not apply to rustc"));
        }
    }

    fn check_build_branches(
        &mut self,
        branches: Option<&[String]>,
        manifest: Option<&Manifest>,
        line: Option<usize>,
        owner: &str,
    ) {
        let Some(branches) = branches else {
            return;
        };
        if branches.is_empty() {
            self.report(
                codes::E_BRANCH,
                BUILD_FILE,
                line,
                format!("{owner}: branches must not be empty; omit it for all supported branches"),
            );
        }
        let mut versions = BTreeSet::new();
        for branch in branches {
            match branch_version(branch) {
                None => self.report(
                    codes::E_BRANCH,
                    BUILD_FILE,
                    line,
                    format!("{owner}: branch {branch:?} must be androidNN-major.minor"),
                ),
                Some(version) => {
                    if !versions.insert(version.clone()) {
                        self.report(codes::E_BRANCH, BUILD_FILE, line, format!("{owner}: multiple branches have kernel version {version}; Kbuild cannot distinguish them"));
                    }
                }
            }
            if manifest.is_some_and(|m| {
                !m.support
                    .branches
                    .iter()
                    .any(|s| s == ANY_BRANCH || s == branch)
            }) {
                self.report(
                    codes::E_BRANCH,
                    BUILD_FILE,
                    line,
                    format!("{owner}: branch {branch:?} is not in support.branches"),
                );
            }
            // The guard only sees VERSION.PATCHLEVEL, so another supported
            // branch with the same kernel version would build it too.
            if let (Some(m), Some(version)) = (manifest, branch_version(branch)) {
                for other in &m.support.branches {
                    if other != branch && branch_version(other).as_deref() == Some(version.as_str())
                    {
                        self.report(codes::E_BRANCH, BUILD_FILE, line, format!("{owner}: branch {branch:?} and supported branch {other:?} have the same kernel version {version}; Kbuild cannot tell them apart"));
                    }
                }
            }
        }
    }

    fn check_when(
        &mut self,
        options: Option<&Options>,
        key: &str,
        line: Option<usize>,
        what: &str,
        module: bool,
    ) {
        let Some(options) = options else { return };
        match options.get(key) {
            None => self.report(
                codes::E_REF,
                BUILD_FILE,
                line,
                format!("{what}: when = {key:?} is not a key of {CONFIG_FILE}"),
            ),
            Some(option) if !option.spec.kind.is_boolean() => self.report(
                codes::E_TYPE,
                BUILD_FILE,
                line,
                format!(
                    "{what}: when = {key:?} is a {} option, not bool or tristate",
                    option.spec.kind.as_str()
                ),
            ),
            Some(option) if module && option.spec.kind != OptionType::Tristate => self.report(
                codes::E_MODE,
                BUILD_FILE,
                line,
                format!(
                    "{what}: when = {key:?} must be tristate in a feature that supports module mode"
                ),
            ),
            Some(_) => {}
        }
    }

    fn check_include_dirs(&mut self, field: &str, dirs: &[String]) {
        for dir in dirs {
            let dir = dir.trim_end_matches('/');
            // `.` names the feature directory itself. A contribution's
            // `host_include_dirs` reach every object of the host, so there
            // it must name a subdirectory.
            if dir == "." && field == "local_include_dirs" {
                continue;
            }
            if !is_relative_path(dir)
                || make_unsafe(dir)
                || dir.contains(char::is_whitespace)
                || !self.has_dir(dir)
            {
                let line = self.line_of_str(BUILD_FILE, dir);
                self.report(
                    codes::E_SRC,
                    BUILD_FILE,
                    line,
                    format!("{field} entry {dir} is not a directory of the feature"),
                );
            }
        }
    }

    fn check_cflags(&mut self, cflags: &[String]) {
        for flag in cflags {
            if make_unsafe(flag) {
                let line = self.line_of_str(BUILD_FILE, flag);
                self.report(codes::E_PARSE, BUILD_FILE, line, format!("cflags entry {flag:?} must not contain $, #, control characters or a trailing backslash; use include_dirs or local_include_dirs for paths"));
            }
        }
    }

    /// The modinfo block is appended to `into` and uses the macros as the
    /// end of the file leaves them, so the file must not `#define` or
    /// `#undef` any of them.
    fn check_modinfo_macros(&mut self, into: &str, name: &str) {
        const MACROS: [&str; 5] = [
            "MODULE_INFO",
            "MODULE_LICENSE",
            "MODULE_AUTHOR",
            "MODULE_DESCRIPTION",
            "__MODULE_INFO",
        ];
        let Some(text) = self.source_text(into) else {
            return;
        };
        let blanked = blank_comments(&text);
        for (index, line) in blanked.lines().enumerate() {
            let Some(rest) = line.trim_start().strip_prefix('#') else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest
                .strip_prefix("define")
                .or_else(|| rest.strip_prefix("undef"))
            else {
                continue;
            };
            if !rest.starts_with([' ', '\t']) {
                continue;
            }
            let ident: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if MACROS.contains(&ident.as_str()) {
                self.report(
                    codes::E_MODINFO,
                    into,
                    Some(index + 1),
                    format!("object {name}: {into} redefines or undefines {ident}, which the modinfo block appended to it uses"),
                );
            }
        }
    }

    /// The Rust entry `entry` of a contributor, the `count`th Rust entry of
    /// its `build.toml`: exactly the crate root, no per-file C arguments,
    /// no bindgen, and nothing in the crate that belongs to a feature
    /// with its own module or `[rust]`: module macros, parameters, native
    /// exports and trace declarations.
    fn check_contributed_rust(
        &mut self,
        entry: &Contribute,
        line: Option<usize>,
        what: &str,
        count: usize,
    ) {
        const F: &str = BUILD_FILE;
        if entry.sources != [RUST_ROOT] {
            self.report(codes::E_LAYOUT, F, line, format!("{what}: a Rust entry lists exactly [\"{RUST_ROOT}\"], the crate root, which declares the other modules; C and assembler sources go in another entry"));
        }
        if count == 2 {
            self.report(
                codes::E_LAYOUT,
                F,
                line,
                format!("{what}: a contributor has at most one Rust entry, its one crate"),
            );
        }
        if !entry.cflags.is_empty() || !entry.local_include_dirs.is_empty() {
            self.report(codes::E_RUST, F, line, format!("{what}: per-file cflags/local_include_dirs apply to Rust source {RUST_ROOT}; CFLAGS_ does not apply to rustc"));
        }
        if count > 1 {
            return;
        }
        let headers: Vec<String> = bindings_headers(self.feature.paths.iter().map(String::as_str))
            .into_iter()
            .map(str::to_string)
            .collect();
        for header in headers {
            self.report(codes::E_RUST, &header, None, format!("a contributor runs no bindgen, and {header} is a bindgen input; give the header another name"));
        }
        let rust = |path: &str| !path.starts_with("patches/");
        let mut found: Vec<(&'static str, String, Option<usize>, String)> = Vec::new();
        for file in self.facts.modules.files.iter().filter(|f| rust(&f.path)) {
            if file.lunar_name.is_some() || file.stated != Default::default() {
                found.push((codes::E_MODINFO, file.path.clone(), file.lunar_name.as_ref().map(|n| n.line as usize), format!("{} has a module or driver macro; a contributor's crate is built into its host's module, whose module information comes from the host only", file.path)));
            }
        }
        for file in self.facts.params.files.iter().filter(|f| rust(&f.path)) {
            if !file.blocks.is_empty() || !file.declared.is_empty() {
                found.push((codes::E_RUST, file.path.clone(), file.blocks.first().map(|l| *l as usize), format!("{} declares module parameters with lunar::params!; the parameters of a module belong to its host", file.path)));
            }
        }
        for file in self
            .facts
            .native_exports
            .files
            .iter()
            .filter(|f| rust(&f.path))
        {
            if !file.items.is_empty() {
                found.push((codes::E_RUST, file.path.clone(), None, format!("{} has #[lunar::export]; a contributor has no [rust], and only a feature with one exports Rust", file.path)));
            }
        }
        match self.feature.facts().and_then(|facts| facts.trace_decls()) {
            Ok(traces) => {
                for file in traces.files.iter().filter(|f| rust(&f.path)) {
                    found.push((
                        codes::E_RUST,
                        file.path.clone(),
                        None,
                        format!(
                            "{} declares trace events; a contributor declares none",
                            file.path
                        ),
                    ));
                }
            }
            Err(err) => found.push((
                codes::E_RUST,
                F.to_string(),
                line,
                format!("{what}: the trace declarations of the crate could not be read, and a contributor declares none: {err:#}"),
            )),
        }
        for (code, path, line, message) in found {
            self.report(code, &path, line, message);
        }
    }

    /// The layout of the crate of the contributor's Rust entry `entry`
    /// once it is staged in `contrib/<ID>/` as an object named after the
    /// last ID segment: a name that is a C identifier, no other file that
    /// builds the root's or the glue unit's object file, and, with glue,
    /// no C beside it, since an object glue unit owns all its feature's
    /// sources.
    fn check_contributed_crate(&mut self, build: &BuildSpec, entry: &Contribute, text: &str) {
        const F: &str = BUILD_FILE;
        let id = self.feature.id.clone();
        let name = contributed_name(&id).to_string();
        let root = contributed_root(&id);
        let line = build
            .contribute
            .iter()
            .find(|spanned| spanned.get_ref().is_rust())
            .map(|spanned| line_of(text, spanned.span().start));
        if name.starts_with(|c: char| c.is_ascii_digit()) {
            self.report(codes::E_LAYOUT, F, line, format!("the last segment {name} of {id} names the object and the crate ({name}_main) of its Rust entry, and must not start with a digit"));
        }
        if self.has_file(&root) || self.has_dir(&root) {
            self.report(codes::E_LAYOUT, &root, None, format!("the build stages the Rust root {RUST_ROOT} of {id} as {root}, which already exists; rename it"));
        }
        let mut stems = vec![format!("{name}_main")];
        if entry.glue {
            stems.push(format!("{name}_glue.gen"));
        }
        let others: Vec<&Contribute> = build
            .contribute
            .iter()
            .map(|spanned| spanned.get_ref())
            .filter(|other| !other.is_rust())
            .collect();
        for source in others.iter().flat_map(|other| &other.sources) {
            if stem(source).is_some_and(|s| stems.iter().any(|t| t == s)) {
                self.report(
                    codes::E_LAYOUT,
                    F,
                    self.line_of_str(F, source).or(line),
                    format!("source {source} builds {}.o, an object file of the Rust entry of {id} in contrib/{id}/; rename the source", stem(source).unwrap_or(source)),
                );
            }
        }
        if !entry.glue {
            return;
        }
        if !others.is_empty() || !build.flags.not_built.is_empty() {
            self.report(codes::E_LAYOUT, F, line, format!("contribution to object {}: with glue = true the crate is an object glue unit, which owns all the sources of {id}; a contributor with glue has no other contribute entry and no flags.not_built", entry.object));
        }
        let c_files: Vec<String> = self
            .feature
            .paths
            .iter()
            .filter(|path| path.ends_with(".c") && !under(path, "patches"))
            .filter(|path| {
                !others.iter().any(|other| other.sources.contains(path))
                    && !build.flags.not_built.contains(path)
            })
            .cloned()
            .collect();
        for path in c_files {
            self.report(codes::E_LAYOUT, &path, None, format!("{path} is C beside the Rust entry with glue = true of {id}, whose object glue unit owns all its sources; remove the file or the glue"));
        }
    }

    /// A contributed source is built into its host's object, whose module
    /// information comes from the host only.
    fn check_contributed_modinfo(&mut self, source: &str) {
        let Some(text) = self.source_text(source) else {
            return;
        };
        let blanked = blank_comments(&text);
        for call in [
            "module_init(",
            "module_exit(",
            "MODULE_LICENSE(",
            "MODULE_AUTHOR(",
            "MODULE_DESCRIPTION(",
            "MODULE_INFO(",
        ] {
            if let Some(offset) = blanked.find(call) {
                self.report(
                    codes::E_MODINFO,
                    source,
                    Some(line_of(&blanked, offset)),
                    format!("contributed source {source} has {call}…); module initialization and information come from the host only"),
                );
            }
        }
    }
}

/// `<struct>.<field>[<index>]`.
pub(crate) fn is_slot(slot: &str) -> bool {
    let ident = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let Some((structure, rest)) = slot.split_once('.') else {
        return false;
    };
    let Some((field, index)) = rest.split_once('[') else {
        return false;
    };
    let Some(index) = index.strip_suffix(']') else {
        return false;
    };
    ident(structure)
        && ident(field)
        && !index.is_empty()
        && index.chars().all(|c| c.is_ascii_digit())
}

fn is_hex(value: &str) -> bool {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The numeric value of an int (integer) or hex (`"0x…"`) value.
fn number(kind: OptionType, value: &Value) -> Option<i128> {
    match (kind, value) {
        (OptionType::Int, Value::Integer(n)) => Some(i128::from(*n)),
        (OptionType::Hex, Value::String(s)) if is_hex(s) => {
            u64::from_str_radix(&s[2..], 16).ok().map(i128::from)
        }
        _ => None,
    }
}

/// Whether `value` fits the type of a `[params]` entry (one element of an
/// array).
pub(crate) fn param_value_fits(param: &Param, value: &Value) -> bool {
    match (param.kind, value) {
        (Some(ParamType::Bool), Value::Boolean(_)) => true,
        (Some(ParamType::Int), Value::Integer(_)) => true,
        (Some(ParamType::Uint), Value::Integer(n)) => *n >= 0,
        (Some(ParamType::String), Value::String(s)) => !s.contains(['"', '\n', '\r']),
        (Some(ParamType::Enum), Value::String(s)) => {
            param.values.as_ref().is_some_and(|v| v.contains(s))
        }
        _ => false,
    }
}

/// `text` with the lines of each `#define` (and their `\\` continuation
/// lines) blanked, so that offsets and line numbers stay.
pub(crate) fn without_defines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_define = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        if !in_define {
            let directive = body.trim_start().strip_prefix('#').map(str::trim_start);
            in_define = directive.is_some_and(|d| d.starts_with("define"));
        }
        if in_define {
            for c in line.chars() {
                match c {
                    '\n' => out.push('\n'),
                    c => out.extend(std::iter::repeat_n(' ', c.len_utf8())),
                }
            }
            in_define = body.trim_end().ends_with('\\');
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Whether `branch` is a KMI branch name: `android<N>-<major>.<minor>`.
pub(crate) fn is_kmi_branch(branch: &str) -> bool {
    let Some(rest) = branch.strip_prefix("android") else {
        return false;
    };
    let Some((release, version)) = rest.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(release)
        && version
            .split_once('.')
            .is_some_and(|(major, minor)| digits(major) && digits(minor))
}

/// Whether `value` fits the option's type (`default` and `[preset]`).
pub(crate) fn value_fits(option: &ConfigOption, value: &Value) -> Result<(), String> {
    let ok = match (option.spec.kind, value) {
        (OptionType::Bool, Value::Boolean(_)) => true,
        // true is y (m in module form), false is n.
        (OptionType::Tristate, Value::Boolean(_)) => true,
        (OptionType::Tristate, Value::String(s)) => s == "m",
        (OptionType::String, Value::String(_)) => true,
        (OptionType::Int, Value::Integer(_)) => true,
        (OptionType::Hex, Value::String(s)) => is_hex(s),
        (OptionType::Enum, Value::String(s)) => option.value(s).is_some(),
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let expected = match option.spec.kind {
        OptionType::Bool => "true or false".to_string(),
        OptionType::Tristate => "true, false or \"m\"".to_string(),
        OptionType::String => "a string".to_string(),
        OptionType::Int => "an integer".to_string(),
        OptionType::Hex => "a \"0x…\" string".to_string(),
        OptionType::Enum => format!(
            "one of {}",
            option
                .values
                .iter()
                .map(|v| format!("{:?}", v.name))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    Err(format!(
        "{value} does not fit {} option {}: expected {expected}",
        option.spec.kind.as_str(),
        option.key
    ))
}

/// Whether `text` could change the Kbuild line it is pasted into: a `$`
/// expands, `#` starts a comment, a control character (a newline) starts a
/// new line and a trailing backslash joins the next one.
pub(crate) fn make_unsafe(text: &str) -> bool {
    text.chars().any(|c| c.is_control() || c == '$' || c == '#') || text.ends_with('\\')
}

/// Whether a `kbuild_extra` line is on the whitelist: blank, a full-line
/// comment, `[override ](AFLAGS|CFLAGS|CPPFLAGS)_<path>.o := or += …`, or
/// `$(obj)/<path>: <prerequisites>`. Anything else could add objects (by a
/// computed name such as `obj${E}-y` or through `$(eval)`), so it is refused
/// rather than recognised. The right side of `:=` and the prerequisites of
/// a rule expand while make reads the Kbuild, so every `$` on the line must
/// be a reference to `srctree`, `src`, `obj` or `objtree` (`$(x)` or
/// `${x}`) or open `$(wildcard …)`; `call`, `eval`, `shell`, `foreach` and
/// every other function or variable are refused. A rule may not set
/// target-specific variables.
fn kbuild_extra_line_allowed(raw: &str) -> bool {
    fn path_len(text: &str) -> usize {
        text.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
            .unwrap_or(text.len())
    }
    let trimmed = raw.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    let dollar_ok = |i: usize| -> bool {
        let close = match raw.as_bytes().get(i + 1) {
            Some(b'(') => ')',
            Some(b'{') => '}',
            _ => return false,
        };
        let inner = &raw[i + 2..];
        ["srctree", "src", "objtree", "obj"].iter().any(|name| {
            inner
                .strip_prefix(name)
                .is_some_and(|r| r.starts_with(close))
        }) || inner.starts_with("wildcard ")
    };
    if raw.match_indices('$').any(|(i, _)| !dollar_ok(i)) {
        return false;
    }
    if let Some(rest) = raw.strip_prefix("$(obj)/") {
        let n = path_len(rest);
        let after = rest[n..].trim_start_matches([' ', '\t']);
        return n > 0
            && after.starts_with(':')
            && !after[1..].starts_with([':', '='])
            && !after.contains('=');
    }
    let lhs = raw.strip_prefix("override ").unwrap_or(raw);
    let Some(rest) = ["AFLAGS_", "CFLAGS_", "CPPFLAGS_"]
        .iter()
        .find_map(|prefix| lhs.strip_prefix(prefix))
    else {
        return false;
    };
    let n = path_len(rest);
    let path = &rest[..n];
    let after = rest[n..].trim_start_matches([' ', '\t']);
    path.len() > 2 && path.ends_with(".o") && (after.starts_with(":=") || after.starts_with("+="))
}

/// `path` relative to the feature directory `base` (a directory of the
/// feature, "" for its root), with `.` and `..` resolved; `None` when it
/// leaves the feature or is absolute.
fn normalize_relative(base: &str, path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Whether `listed` names the same modules as `built`, in any order.
fn same_names(listed: &[String], built: &[&str]) -> bool {
    let mut listed: Vec<&str> = listed.iter().map(String::as_str).collect();
    let mut built = built.to_vec();
    listed.sort_unstable();
    listed.dedup();
    built.sort_unstable();
    listed == built
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misc_of_another_repository_counts_below_its_namespace() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[]);
        crate::build::index::test_add_repository(&mut index, "acme", "acme", &[]);
        for n in 0..=MISC_LIMIT {
            let id = format!("acme/misc/m{n}");
            let feature = crate::build::index::IndexedFeature {
                id: id.clone(),
                texts: BTreeMap::new(),
                paths: Vec::new(),
                aliases: Vec::new(),
                visibility: None,
                facts: crate::build::facts::FactState::of(&[]),
            };
            index.features.insert(id, feature);
        }
        let mut problems = Vec::new();
        misc_crowded(&index, &mut problems);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].file, "acme/misc");
    }

    #[test]
    fn crc_pins_are_found_in_code_only() {
        let pins = |text: &str| {
            crc_pins_in(text)
                .into_iter()
                .map(|site| (site.symbol, site.line))
                .collect::<Vec<_>>()
        };
        let found = |pairs: &[(&str, usize)]| {
            pairs
                .iter()
                .map(|(s, l)| (s.to_string(), *l))
                .collect::<Vec<_>>()
        };
        assert!(pins("int a;\n").is_empty());
        // Lines are counted in the source, past comments with wide characters.
        assert_eq!(
            pins(
                "/* 中文注释 */\nANDROID_KABI_CRC_PIN(a, 0x1);\nANDROID_KABI_CRC_PIN(\n\tb,\n\t0x2);\n"
            ),
            found(&[("a", 2), ("b", 3)])
        );
        // Comments, literals, other identifiers and a name without arguments.
        assert!(
            pins(concat!(
                "// ANDROID_KABI_CRC_PIN(c1, 0x1);\n",
                "/* ANDROID_KABI_CRC_PIN(c2, 0x1);\n   ANDROID_KABI_CRC_PIN(c3, 0x1); */\n",
                "const char *s = \"ANDROID_KABI_CRC_PIN(s1, 0x1)\";\n",
                "const char *t = \"\\\" ANDROID_KABI_CRC_PIN(s2, 0x1)\";\n",
                "MY_ANDROID_KABI_CRC_PIN(other, 0x1);\n",
                "int ANDROID_KABI_CRC_PIN;\n",
            ))
            .is_empty()
        );
        // Directives and their continued lines; a pin that a #define wraps
        // is not found.
        assert_eq!(
            pins(concat!(
                "#define ANDROID_KABI_CRC_PIN(sym, crc) \\\n",
                "\tstatic const int __pin_##sym = crc\n",
                "#define PINS \\\n",
                "\tANDROID_KABI_CRC_PIN(m1, 0x1); \\\n",
                "\tANDROID_KABI_CRC_PIN(m2, 0x2)\n",
                "#define PIN(s) ANDROID_KABI_CRC_PIN(s, 0x1)\n",
                "#ifdef ANDROID_KABI_CRC_PIN\n",
                "ANDROID_KABI_CRC_PIN(live, 0x1);\n",
                "#endif\n",
            )),
            found(&[("live", 8)])
        );
        // #if 0 up to its own #else, #elif or #endif; other conditionals count.
        assert_eq!(
            pins(concat!(
                "#if 0\n",
                "ANDROID_KABI_CRC_PIN(d1, 0x1);\n",
                "#ifdef X\n",
                "ANDROID_KABI_CRC_PIN(d2, 0x1);\n",
                "#else\n",
                "ANDROID_KABI_CRC_PIN(d3, 0x1);\n",
                "#endif\n",
                "#else\n",
                "ANDROID_KABI_CRC_PIN(e1, 0x1);\n",
                "#endif\n",
                "#  if (0)\n",
                "ANDROID_KABI_CRC_PIN(d4, 0x1);\n",
                "#elif defined(Y)\n",
                "ANDROID_KABI_CRC_PIN(e2, 0x1);\n",
                "#endif\n",
                "#if 0 /* off */\n",
                "ANDROID_KABI_CRC_PIN(d5, 0x1);\n",
                "#endif\n",
                "#if 1\n",
                "ANDROID_KABI_CRC_PIN(e3, 0x1);\n",
                "#else\n",
                "ANDROID_KABI_CRC_PIN(e4, 0x1);\n",
                "#endif\n",
            )),
            found(&[("e1", 9), ("e2", 14), ("e3", 20), ("e4", 22)])
        );
    }

    #[test]
    fn crc_pins_carry_their_value_and_whether_a_comment_says_why() {
        let sites = crc_pins_in(concat!(
            "EXPORT_SYMBOL_GPL(a);\n",
            "\n",
            "#ifdef ANDROID_KABI_CRC_PIN\n",
            "#if X\n",
            "ANDROID_KABI_CRC_PIN(a, 0xB5FB75E5);\n",
            "ANDROID_KABI_CRC_PIN(b,\n",
            "\t\t     0x1);\n",
            "#else\n",
            "ANDROID_KABI_CRC_PIN(a, 0x00000002);\n",
            "#endif\n",
            "#endif\n",
            "/* Stock DWARF is unavailable. */\n",
            "#ifdef ANDROID_KABI_CRC_PIN\n",
            "ANDROID_KABI_CRC_PIN(c, 0x3);\n",
            "static_assert(sizeof(int) == 4);\n",
            "ANDROID_KABI_CRC_PIN(d, CRC_OF_D);\n",
            "int x; // trailing\n",
            "ANDROID_KABI_CRC_PIN(e, 0x5);\n",
            "/*\n",
            " * the middle of a block comment\n",
            " */\n",
            "\n",
            "ANDROID_KABI_CRC_PIN(f, 0x6);\n",
        ));
        let found: Vec<(&str, Option<&str>, usize, bool)> = sites
            .iter()
            .map(|s| (s.symbol.as_str(), s.crc.as_deref(), s.line, s.commented))
            .collect();
        assert_eq!(
            found,
            [
                ("a", Some("0xb5fb75e5"), 5, false),
                ("b", Some("0x00000001"), 6, false),
                ("a", Some("0x00000002"), 9, false),
                ("c", Some("0x00000003"), 14, true),
                ("d", None, 16, true),
                ("e", Some("0x00000005"), 18, false),
                ("f", Some("0x00000006"), 23, true),
            ]
        );
    }

    #[test]
    fn a_comment_covers_pins_and_statements_that_span_lines() {
        let commented = |text: &str| -> Vec<(String, bool)> {
            crc_pins_in(text)
                .into_iter()
                .map(|s| (s.symbol, s.commented))
                .collect()
        };
        let both = |a: bool, b: bool| vec![("a".to_string(), a), ("b".to_string(), b)];
        // A pin whose parenthesis opens on the next line, and a pin after it that shares
        // its comment.
        assert_eq!(
            commented(
                "/* Stock DWARF is unavailable. */\nANDROID_KABI_CRC_PIN\n\t(a, 0x1);\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, true)
        );
        assert_eq!(
            commented(
                "/* Why. */\nANDROID_KABI_CRC_PIN\n\n(a,\n 0x1);\nANDROID_KABI_CRC_PIN (b, 0x2);\n"
            ),
            both(true, true)
        );
        // An assertion over several lines, and a directive with continued lines.
        assert_eq!(
            commented(
                "/* Why. */\nANDROID_KABI_CRC_PIN(a, 0x1);\nstatic_assert(sizeof(struct x) ==\n\t      sizeof(struct y));\nBUILD_BUG_ON(\n\tsizeof(int) != 4);\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, true)
        );
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\n#define PAIR(x) \\\n\t(x) + \\\n\t(x)\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, true)
        );
        // Code between them still needs a comment of its own.
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\nint\nx = (1 +\n 2);\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, false)
        );
        // An assertion that a directive opens and never closes is not one, and the code
        // below it is a boundary; so is an unmatched assertion outside a directive.
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\n#define CHECK(x) static_assert((x)\nint y;\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, false)
        );
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\nstatic_assert(sizeof(int) == 4\nint y;\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, false)
        );
        // Code after an assertion on its line is a boundary; blanks before the `;` and
        // after it are not.
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\nstatic_assert(sizeof(int) == 4); int y;\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, false)
        );
        assert_eq!(
            commented(
                "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\n\tBUILD_BUG_ON(sizeof(int) != 4) ; \nANDROID_KABI_CRC_PIN(b, 0x2);\n"
            ),
            both(true, true)
        );
        // A directive inside an assertion does not count toward its parentheses, in
        // each of the three forms.
        for name in ["static_assert", "_Static_assert", "BUILD_BUG_ON"] {
            assert_eq!(
                commented(&format!(
                    "// Why.\nANDROID_KABI_CRC_PIN(a, 0x1);\n{name}(\n#define OPEN (\n1);\nANDROID_KABI_CRC_PIN(b, 0x2);\n"
                )),
                both(true, true),
                "{name}"
            );
        }
    }

    #[test]
    fn bindgen_names_reject_duplicate_empty_and_pattern_entries() {
        let valid = |names: &[&str]| {
            valid_bindgen_names(&names.iter().map(|name| (*name).into()).collect::<Vec<_>>())
        };
        assert!(valid(&["COUNT", "counter32", "__entry"]));
        assert!(valid(&[]));
        for names in [
            &["foo", "foo"][..],
            &[""],
            &["0entry"],
            &["a|.*"],
            &["a'"],
            &["a-b"],
        ] {
            assert!(!valid(names), "{names:?}");
        }
    }

    #[test]
    fn shared_restricted_hooks_require_two_explicit_null_slots() {
        let selected = vec![
            "walt".to_string(),
            "helper".to_string(),
            "third".to_string(),
        ];
        let site = |id: &str, null_data| Site {
            file: format!("{id}/hooks.c"),
            line: 1,
            null_data,
        };
        let mut hooks = BTreeMap::new();
        hooks.insert(
            "walt".to_string(),
            BTreeMap::from([("enqueue_task".to_string(), vec![site("walt", true)])]),
        );
        hooks.insert(
            "helper".to_string(),
            BTreeMap::from([("enqueue_task".to_string(), vec![site("helper", true)])]),
        );
        assert!(rvh_problems(&hooks, &BTreeMap::new(), &selected, |_| false).is_empty());
        hooks
            .get_mut("helper")
            .unwrap()
            .get_mut("enqueue_task")
            .unwrap()[0]
            .null_data = false;
        assert_eq!(
            rvh_problems(&hooks, &BTreeMap::new(), &selected, |_| false).len(),
            1
        );
        hooks
            .get_mut("helper")
            .unwrap()
            .get_mut("enqueue_task")
            .unwrap()[0]
            .null_data = true;
        hooks.insert(
            "third".to_string(),
            BTreeMap::from([("enqueue_task".to_string(), vec![site("third", true)])]),
        );
        assert_eq!(
            rvh_problems(&hooks, &BTreeMap::new(), &selected, |_| false).len(),
            1
        );
    }

    #[test]
    fn kbuild_extra_takes_only_whitelisted_lines() {
        for line in [
            "",
            "  ",
            "# obj-y += x.o",
            "$(obj)/x.o: foo-generated.h",
            "$(obj)/generated_blobs.o: $(wildcard $(srctree)/$(src)/blobs/*.ko.zst)",
            "AFLAGS_x.o := -include foo-generated.h",
            "CFLAGS_x.o += -include foo-generated.h",
            "CFLAGS_x.o += -DX # obj-y is generated",
            "CPPFLAGS_sub/y.o := -DY",
            "CFLAGS_x.o += -I${srctree}/mm -I$(objtree)/include -I$(obj)",
            "override CFLAGS_x.o += -DZ",
            "AFLAGS_generated_blobs.o := -Ulinux -Uunix -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs",
        ] {
            assert!(kbuild_extra_line_allowed(line), "{line:?}");
        }
        for line in [
            "obj-y += x.o",
            "obj${EMPTY}-y += x.o",
            "obj$(E)-y += x.o",
            "${eval obj-y := b.o}",
            "$(eval obj-y := b.o)",
            "CFLAGS_x.o := $(eval obj-y += b.o)",
            "CFLAGS_a.o := $(call eval, obj-y := b.o a.o)",
            "CFLAGS_a.o := $(shell touch x)",
            "CFLAGS_a.o := $(foreach v,a,$(v))",
            "CFLAGS_a.o := ${call eval, obj-y := b.o}",
            "CFLAGS_a.o := $(CC)",
            "CFLAGS_a.o := $(srctree_x)",
            "CFLAGS_a.o := $(src",
            "CFLAGS_a.o := $$(x)",
            "CFLAGS_a.o := $@",
            "CFLAGS_a.o := $(wildcard $(call eval, obj-y := b.o))",
            "$(obj)/x.o: $(shell touch x)",
            "$(obj)/x.o: $(eval obj-y += b.o)",
            "$(obj)/x.o: obj-y += b.o",
            "$(obj)/x.o:: a",
            "$(obj)/x.o := a",
            "$(obj)/: a",
            "blobs-y := a.o",
            "lunar_info-objs = b.o",
            "override obj-y := b.o",
            "export obj-m += b.o",
            "CFLAGS_x.o = -DX",
            "CFLAGS_x.o ?= -DX",
            "CFLAGS_.o += -DX",
            "CFLAGS_x.c += -DX",
            "CFLAGS_$(x).o += -DX",
            " CFLAGS_x.o += -DX",
            "include $(src)/other.mk",
            "ccflags-y += -DX",
            "rustflags-y += --extern lunar --extern lunar_core",
            "always-y += helpers.prefix-ok",
            "targets += helpers.prefix-ok",
            "cmd_prefix = $(NM) --defined-only $<",
        ] {
            assert!(!kbuild_extra_line_allowed(line), "{line:?}");
        }
    }

    #[test]
    fn comments_are_blanked_and_literals_kept() {
        let text = "a(); // b();\n/* c();\n d(); */ e(\"//x\", '\"');\n";
        let blanked = blank_comments(text);
        assert_eq!(blanked.lines().count(), text.lines().count());
        assert_eq!(blanked.chars().count(), text.chars().count());
        assert!(blanked.contains("a();") && blanked.contains("e(\"//x\", '\"');"));
        assert!(!blanked.contains("b()") && !blanked.contains("c()") && !blanked.contains("d()"));
    }

    #[test]
    fn slots_and_hex_values() {
        assert!(is_slot("mem_cgroup.android_oem_data1[0]"));
        for bad in [
            "mem_cgroup.x",
            "a[0]",
            "a.b[]",
            "a.b[x]",
            "1a.b[0]",
            "a.b[0]x",
        ] {
            assert!(!is_slot(bad), "{bad}");
        }
        assert!(is_hex("0x1f") && is_hex("0XAB") && !is_hex("0x") && !is_hex("12"));
    }
}
