// SPDX-License-Identifier: Apache-2.0
//! v2 features: `manifest.toml`, `config.toml` and `build.toml`, parsed and
//! checked. Every table rejects unknown fields. Generating Kconfig, Kbuild
//! and fragments from them is in `render`.

pub mod bindgen_names;
pub mod check;
pub(crate) mod deps;
pub mod derive;
pub mod generated;
pub mod glue_scan;
mod hooks;
pub mod layout;
pub mod legacy;
pub(crate) mod literal;
#[expect(
    clippy::module_inception,
    reason = "the module is named after manifest.toml, the file whose schema it holds"
)]
pub mod manifest;
pub mod modinfo;
pub mod objects;
pub mod options;
pub mod params;
mod readme;
pub mod render;

use anyhow::Result;

use crate::build::facts::{FactState, FeatureFacts};
use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{
    BUILD_FILE, CONFIG_FILE, IndexedFeature, README_FILE, V2_FILES, definition_text,
};
use crate::build::manifest::modinfo::SourceFacts;
use crate::build::problem::{Problem, codes, column_of, line_of};
use lunar_plugin_api::scan::RustModules;

pub use check::{CheckOptions, CheckReport, KernelCheck, check, check_selected};
pub use manifest::{Manifest, Subsystem};
pub use objects::BuildSpec;
pub use options::{EnableDefaults, Options};
pub use render::V2Feature;

/// The three files of a v2 feature, each `None` when it is missing or does
/// not parse (the problem is recorded instead), with the derived values
/// filled in.
#[derive(Debug, Clone, Default)]
pub struct ParsedFeature {
    pub id: String,
    pub manifest: Option<Manifest>,
    pub options: Option<Options>,
    pub build: Option<BuildSpec>,
    /// The derived, default and overriding values, for `explain`.
    pub derived: Vec<derive::Field>,
}

impl ParsedFeature {
    /// The feature this one contributes sources to ([`BuildSpec::host`]).
    pub fn host(&self) -> Option<&str> {
        self.build.as_ref()?.host()
    }

    /// The stock modules the feature replaces, `replaces = true` resolved to
    /// the objects it builds; empty without a manifest.
    pub fn replaced_modules(&self) -> Vec<String> {
        self.manifest.as_ref().map_or_else(Vec::new, |m| {
            m.stock
                .replaced(self.build.iter().flat_map(BuildSpec::object_names))
        })
    }

    /// Whether `replaces = true` cannot be resolved because `build.toml` is
    /// missing or does not parse; [`Self::replaced_modules`] is then empty
    /// although the feature replaces stock modules.
    pub fn replaces_unresolved(&self) -> bool {
        self.build.is_none()
            && self
                .manifest
                .as_ref()
                .is_some_and(|m| m.stock.replaces == Some(manifest::Replaces::Own(true)))
    }
}

/// The vendor of a feature, as far as deriving its definition needs it.
#[derive(Debug, Clone, Copy, Default)]
pub struct VendorOf<'a> {
    /// The vendor's `id` (`lunar`).
    pub id: &'a str,
    /// The vendor's `namespace` (`""` for the root vendor).
    pub namespace: &'a str,
    /// The Rust runtime of the vendor tree, which the derived requires and
    /// Rust build flags name; `None` without one.
    pub runtime: Option<&'a crate::build::rust_runtime::Runtime>,
}

impl VendorOf<'static> {
    /// The root vendor of a repository without `vendor.toml`.
    pub const ROOT: Self = VendorOf {
        id: crate::config::LUNAR_VENDOR,
        namespace: "",
        runtime: None,
    };
}

impl<'a> VendorOf<'a> {
    /// The vendor with the Rust runtime `runtime`.
    pub fn with_runtime(self, runtime: Option<&'a crate::build::rust_runtime::Runtime>) -> Self {
        VendorOf { runtime, ..self }
    }
}

/// The enable option defaults of feature `id` with `manifest` (none without
/// one) of `vendor`.
pub fn enable_defaults(
    id: &str,
    manifest: Option<&Manifest>,
    vendor: VendorOf<'_>,
) -> EnableDefaults {
    let prefix = options::vendor_symbol_prefix(vendor.id);
    match manifest {
        Some(m) => EnableDefaults::new(id, &prefix, vendor.namespace, &m.support.modes, &m.name),
        None => EnableDefaults {
            symbol: options::enable_symbol(&prefix, vendor.namespace, id),
            ..EnableDefaults::symbols_only(id)
        },
    }
}

/// Parses the definition files of an indexed v2 feature of `vendor` and
/// derives what they leave out, except the `[params]` entries and fields, which need the
/// sources ([`derive::params`]). Missing files, parse errors and the
/// problems of deriving are added to `problems`.
/// An error when the source facts of `feature` were never attached.
pub fn parse(
    feature: &IndexedFeature,
    vendor: VendorOf<'_>,
    problems: &mut Vec<Problem>,
) -> Result<ParsedFeature> {
    let facts = feature.facts()?.derivation(&feature.paths)?;
    Ok(parse_definition(feature, &facts, vendor, problems, false))
}

/// [`parse`] for what does not depend on the Rust sources (the support
/// modes and branches), without the source facts.
pub fn parse_without_facts(
    feature: &IndexedFeature,
    vendor: VendorOf<'_>,
    problems: &mut Vec<Problem>,
) -> ParsedFeature {
    parse_definition(feature, &SourceFacts::default(), vendor, problems, false)
}

/// Collect independent diagnostics after rejecting the removed description.
fn parse_for_check(
    feature: &IndexedFeature,
    vendor: VendorOf<'_>,
    problems: &mut Vec<Problem>,
) -> Result<ParsedFeature> {
    let facts = feature.facts()?.derivation(&feature.paths)?;
    Ok(parse_definition(feature, &facts, vendor, problems, true))
}

fn parse_definition(
    feature: &IndexedFeature,
    facts: &SourceFacts,
    vendor: VendorOf<'_>,
    problems: &mut Vec<Problem>,
    recover: bool,
) -> ParsedFeature {
    let id = feature.id.as_str();
    let mut parsed = ParsedFeature {
        id: id.to_string(),
        ..Default::default()
    };
    let text = |name: &str, problems: &mut Vec<Problem>| {
        let text = feature.texts.get(name);
        // build.toml may be left out: everything in it is derived.
        if text.is_none() && name != BUILD_FILE && !feature.paths.iter().any(|p| p == name) {
            problems.push(Problem::new(
                codes::E_LAYOUT,
                Some(id),
                feature.file(name),
                format!("a v2 feature needs {MANIFEST_FILE} and {CONFIG_FILE}; {name} is missing"),
            ));
        }
        text
    };
    let record =
        |name: &str, text: &str, err: (String, Option<usize>), problems: &mut Vec<Problem>| {
            problems.push(
                Problem::new(codes::E_PARSE, Some(id), feature.file(name), err.0)
                    .at_line(err.1.map(|offset| line_of(text, offset)))
                    .at_column(err.1.map(|offset| column_of(text, offset))),
            );
        };
    let mut derivation = derive::Derivation::default();
    let paragraph = feature
        .texts
        .get(README_FILE)
        .and_then(|text| readme::paragraph(text));
    if paragraph.is_none() {
        problems.push(Problem::new(
            codes::E_DOC,
            Some(id),
            feature.file(README_FILE),
            "write the feature description as the first paragraph after the title in README.md",
        ));
    }
    let manifest_text = text(MANIFEST_FILE, problems);
    // build.toml first: whether include/ is private to the feature decides
    // the derived headers. Its fields and errors are reported after the
    // others, in the order lunar explain has always shown.
    let build_text = feature.texts.get(BUILD_FILE);
    let mut build_derivation = derive::Derivation::default();
    let build = BuildSpec::parse(build_text.map_or("", String::as_str)).map(|mut build| {
        derive::build(
            id,
            &feature.paths,
            &mut build,
            build_text.map(String::as_str),
            facts,
            vendor.runtime,
            &mut build_derivation,
        );
        build
    });
    if let Some(text) = manifest_text {
        let manifest = match Manifest::parse(text) {
            Ok(manifest) => Some(manifest),
            Err(err) => {
                record(MANIFEST_FILE, text, err, problems);
                recover
                    .then(|| Manifest::recover_removed_description(text))
                    .flatten()
            }
        };
        if let Some(mut manifest) = manifest {
            layout::directory(
                id,
                &feature.paths,
                vendor,
                build.as_ref().ok(),
                &mut manifest,
                text,
                &mut derivation,
            );
            derive::requires(
                id,
                &feature.paths,
                &mut manifest,
                build.as_ref().ok(),
                facts,
                vendor.runtime,
                Some(text),
                &mut derivation,
            );
            parsed.manifest = Some(manifest);
        }
    }
    if let Some(text) = text(CONFIG_FILE, problems) {
        let defaults = enable_defaults(id, parsed.manifest.as_ref(), vendor);
        match Options::parse_with(text, &defaults) {
            Ok(mut options) => {
                if let Some(manifest) = &parsed.manifest {
                    derive::enable(id, &options, manifest, text, &mut derivation);
                }
                derive::config(
                    id,
                    &mut options,
                    paragraph.as_deref(),
                    text,
                    &mut derivation,
                );
                parsed.options = Some(options);
            }
            Err(err) => record(CONFIG_FILE, text, err, problems),
        }
    }
    derivation.fields.extend(build_derivation.fields);
    derivation.problems.extend(build_derivation.problems);
    match build {
        Ok(build) => parsed.build = Some(build),
        Err(err) => record(
            BUILD_FILE,
            build_text.map_or("", String::as_str),
            err,
            problems,
        ),
    }
    problems.extend(derivation.problems);
    parsed.derived = derivation.fields;
    parsed
}

/// Derives the object glue of `parsed` (see [`glue_scan::derive`]) from the
/// source facts of `feature` and its headers and export golden, read with
/// `read` (a path relative to the feature; `None` when it cannot be read).
/// An error when the source facts it needs were not read.
pub fn parse_glue(
    feature: &IndexedFeature,
    parsed: &mut ParsedFeature,
    problems: &mut Vec<Problem>,
    read: impl FnMut(&str) -> Option<String>,
) -> Result<()> {
    let Some(build) = parsed.build.as_mut() else {
        return Ok(());
    };
    for problem in
        glue_scan::derive_from(&feature.id, &feature.paths, build, feature.facts()?, read)?
    {
        problems.push(
            Problem::new(
                problem.code,
                Some(&feature.id),
                feature.file(&problem.file),
                problem.message,
            )
            .at_line(problem.line),
        );
    }
    Ok(())
}

/// Derives the variables and functions of the `[rust.bindgen]` of `parsed`
/// (see [`derive::bindgen`]) from what the Rust sources of `feature` take
/// from the bindgen output (its source facts), and its headers and kernel
/// types golden, read with `read` (a path relative to the feature; `None`
/// when it cannot be read). Runs after [`parse_glue`]: the C functions of
/// the object glue are allowlisted as such.
pub fn parse_bindgen(
    feature: &IndexedFeature,
    parsed: &mut ParsedFeature,
    problems: &mut Vec<Problem>,
    mut read: impl FnMut(&str) -> Option<String>,
) -> anyhow::Result<()> {
    let Some(build) = parsed.build.as_mut() else {
        return Ok(());
    };
    let mut excluded: std::collections::BTreeSet<String> = build
        .object
        .iter()
        .filter_map(|object| object.get_ref().derived_glue.as_ref())
        .flat_map(objects::ObjectGlueExt::c_functions)
        .collect();
    let Some(bindgen) = build.rust.as_mut().and_then(|rust| rust.bindgen.as_mut()) else {
        return Ok(());
    };
    let mut allowlisted = bindgen_names::HeaderNames::default();
    let mut declared = bindgen_names::HeaderNames::default();
    for path in feature
        .paths
        .iter()
        .filter(|p| p.ends_with(".h") && !p.starts_with("patches/"))
    {
        let Some(text) = read(path) else {
            continue;
        };
        if bindgen
            .allowlist_file
            .iter()
            .any(|pattern| bindgen_names::path_glob(pattern, path))
        {
            allowlisted.scan(&text);
        }
        declared.scan(&text);
    }
    excluded.extend(allowlisted.types);
    excluded.extend(allowlisted.vars);
    excluded.extend(allowlisted.functions);
    let mut types: std::collections::BTreeSet<String> = declared.types.into_iter().collect();
    if let Some(text) = read(crate::kmi::kernel_types::FILE) {
        let (lines, _) = crate::kmi::kernel_types::parse(&text);
        types.extend(lines.into_iter().map(|line| line.name));
    }
    let uses = feature.facts()?.bindgen_uses()?;
    let mut derivation = derive::Derivation::default();
    derive::bindgen(
        &parsed.id,
        bindgen,
        uses,
        &excluded,
        &types,
        feature.texts.get(BUILD_FILE).map(String::as_str),
        &mut derivation,
    );
    problems.extend(derivation.problems);
    parsed.derived.extend(derivation.fields);
    Ok(())
}

/// Reads what the sources of `feature` state of each module of `parsed`
/// and derives the feature's license from its sources (see
/// [`derive::modinfo`]): the Rust module macros from its source facts, the
/// rest with `read` (a path relative to the feature; `None` when it cannot
/// be read). Without a manifest or a `build.toml` that parses nothing is
/// derived. An error when the source facts it needs were not read.
pub fn parse_modinfo(
    feature: &IndexedFeature,
    parsed: &mut ParsedFeature,
    problems: &mut Vec<Problem>,
    read: impl FnMut(&str) -> Option<String>,
) -> Result<()> {
    let (Some(manifest), Some(build)) = (parsed.manifest.as_mut(), parsed.build.as_mut()) else {
        return Ok(());
    };
    let none = RustModules::default();
    let modules = match crate::build::facts::has_rust(&feature.paths) {
        true => feature.facts()?.modules()?,
        false => &none,
    };
    let mut derivation = derive::Derivation::default();
    derive::modinfo(
        &parsed.id,
        &feature.paths,
        manifest,
        build,
        feature.texts.get(MANIFEST_FILE).map(String::as_str),
        modules,
        read,
        &mut derivation,
    );
    problems.extend(derivation.problems);
    parsed.derived.extend(derivation.fields);
    Ok(())
}

/// Derives `origin.basis` of a backport in `parsed` from the cherry-pick
/// lines of its patches (see [`layout::basis`]), read with `read` (a path
/// relative to the feature; `None` when it cannot be read). Without a
/// manifest nothing is derived.
pub fn parse_basis(
    feature: &IndexedFeature,
    parsed: &mut ParsedFeature,
    problems: &mut Vec<Problem>,
    read: impl FnMut(&str) -> Option<String>,
) {
    let Some(manifest) = parsed.manifest.as_mut() else {
        return;
    };
    let mut derivation = derive::Derivation::default();
    layout::basis(
        &parsed.id,
        manifest,
        feature.texts.get(MANIFEST_FILE).map(String::as_str),
        read,
        &mut derivation,
    );
    problems.extend(derivation.problems);
    parsed.derived.extend(derivation.fields);
}

/// Whether deriving `origin.basis` of `parsed` reads its patches.
fn reads_patches(parsed: &ParsedFeature) -> bool {
    parsed.manifest.as_ref().is_some_and(|m| {
        m.origin.kind == manifest::OriginKind::Backport && !m.integrate.patches.is_empty()
    })
}

/// Derives the `[params]` entries and fields of `parsed` (see [`derive::params`]) from
/// the sources of `feature`: the Rust ones from its source facts, the others
/// read with `read` (a path relative to the feature; `None` when it cannot
/// be read). Without a manifest nothing is derived. An error when the
/// source facts it needs were not read.
pub fn parse_params(
    feature: &IndexedFeature,
    parsed: &mut ParsedFeature,
    problems: &mut Vec<Problem>,
    read: impl FnMut(&str) -> Option<String>,
) -> Result<()> {
    let Some(manifest) = parsed.manifest.as_mut() else {
        return Ok(());
    };
    let declared = params::scan_feature(
        &feature.paths,
        parsed.build.as_ref(),
        feature.facts()?,
        read,
        |path, line, message| {
            problems.push(
                Problem::new(
                    codes::E_PARAM,
                    Some(&feature.id),
                    feature.file(path),
                    message,
                )
                .at_line(Some(line)),
            );
        },
    )?;
    let objects: Vec<String> = parsed
        .build
        .iter()
        .flat_map(|b| &b.object)
        .map(|o| o.get_ref().name.clone())
        .collect();
    let mut derivation = derive::Derivation::default();
    derive::params(
        &parsed.id,
        manifest,
        &objects,
        &declared,
        feature.texts.get(MANIFEST_FILE).map(String::as_str),
        &mut derivation,
    );
    problems.extend(derivation.problems);
    parsed.derived.extend(derivation.fields);
    Ok(())
}

/// The vendor of feature `id` in `index` (the root vendor without
/// `vendor.toml`).
pub fn vendor_in<'a>(index: &'a crate::build::index::VendorIndex, id: &str) -> VendorOf<'a> {
    index
        .vendor_entry_of(id)
        .map_or(VendorOf::ROOT, |v| VendorOf {
            id: &v.manifest.id,
            namespace: &v.manifest.namespace,
            runtime: None,
        })
        .with_runtime(index.runtime.as_ref())
}

/// Parses feature `feature` of `index` with every derived value, the
/// parameters included (their sources read from `index`). The problems are
/// left out: `lunar check` reports them.
pub fn parse_indexed(
    index: &crate::build::index::VendorIndex,
    feature: &IndexedFeature,
) -> Result<ParsedFeature> {
    let mut ignored = Vec::new();
    let mut parsed = parse(feature, vendor_in(index, &feature.id), &mut ignored)?;
    if parsed.manifest.is_none() {
        return Ok(parsed);
    }
    let glue = parsed.build.as_ref().is_some_and(BuildSpec::has_glue);
    let patches = reads_patches(&parsed);
    let bindgen = parsed
        .build
        .as_ref()
        .and_then(|b| b.rust.as_ref())
        .is_some_and(|rust| rust.bindgen.is_some());
    let paths: Vec<String> = feature
        .paths
        .iter()
        .filter(|p| {
            modinfo::is_source(p)
                || modinfo::may_be_included(p)
                || (glue && p.as_str() == glue_scan::GOLDEN)
                || (bindgen && p.as_str() == crate::kmi::kernel_types::FILE)
                || (patches && p.starts_with("patches/"))
        })
        .map(|p| feature.file(p))
        .collect();
    let files = index.read_files_if_present(&paths).unwrap_or_default();
    let read = |path: &str| {
        files
            .get(&feature.file(path))
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    parse_glue(feature, &mut parsed, &mut ignored, read)?;
    parse_bindgen(feature, &mut parsed, &mut ignored, read)?;
    parse_params(feature, &mut parsed, &mut ignored, read)?;
    parse_modinfo(feature, &mut parsed, &mut ignored, read)?;
    parse_basis(feature, &mut parsed, &mut ignored, read);
    Ok(parsed)
}

/// The `E-LIC` errors of feature `feature` of `index` when its
/// `manifest.toml` parses and leaves `[license]` out: the license then
/// comes from the sources' SPDX headers, and a feature without objects, or
/// whose headers differ or are missing, has none. Empty otherwise.
pub fn license_problems(
    index: &crate::build::index::VendorIndex,
    feature: &IndexedFeature,
) -> Result<Vec<Problem>> {
    let mut problems = Vec::new();
    let mut parsed = parse(feature, vendor_in(index, &feature.id), &mut problems)?;
    if parsed.manifest.as_ref().is_none_or(|m| m.license.is_some()) {
        return Ok(Vec::new());
    }
    let paths: Vec<String> = feature
        .paths
        .iter()
        .filter(|p| modinfo::is_source(p) || modinfo::may_be_included(p))
        .map(|p| feature.file(p))
        .collect();
    let files = index.read_files_if_present(&paths).unwrap_or_default();
    let read = |path: &str| {
        files
            .get(&feature.file(path))
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    parse_modinfo(feature, &mut parsed, &mut problems, read)?;
    problems.retain(|p| p.code == codes::E_LIC && p.is_error());
    Ok(problems)
}

/// A v2 feature read from its directory: its files as the index lists them,
/// its definition with every derived value, and the problems of parsing and
/// deriving it.
#[derive(Debug, Clone)]
pub struct DirFeature {
    pub indexed: IndexedFeature,
    pub parsed: ParsedFeature,
    pub problems: Vec<Problem>,
    /// The `id` of the feature's vendor.
    pub vendor: String,
}

impl DirFeature {
    /// The error-level problems as `<file>[:<line>]: <message>` lines.
    pub fn errors(&self) -> Vec<String> {
        self.problems
            .iter()
            .filter(|p| p.level == crate::build::problem::Level::Error)
            .map(|p| match p.line {
                Some(line) => format!("{}:{line}: {}", p.file, p.message),
                None => format!("{}: {}", p.file, p.message),
            })
            .collect()
    }
}

/// Where the vendor of a feature read from a directory comes from, for its
/// derived enable symbol.
#[derive(Debug, Clone, Copy)]
pub enum Vendors<'a> {
    /// The nearest `vendor.toml` from the feature up to the vendor tree's
    /// root, with the Rust runtime of the vendor tree (`None`: none).
    OnDisk {
        runtime: Option<&'a crate::build::rust_runtime::Runtime>,
    },
    /// The vendor index, for a staged tree, which holds the selected
    /// features but no `vendor.toml`.
    Indexed(&'a crate::build::index::VendorIndex),
}

impl Vendors<'_> {
    /// Calls `f` with the vendor of feature `id` below the vendor tree
    /// `root`.
    fn of<R>(
        self,
        root: Option<&std::path::Path>,
        id: &str,
        f: impl FnOnce(VendorOf<'_>) -> R,
    ) -> anyhow::Result<R> {
        match (self, root) {
            (Vendors::Indexed(index), _) => Ok(f(vendor_in(index, id))),
            (Vendors::OnDisk { runtime }, Some(root)) => {
                let vendor = vendor_on_disk(root, id)?;
                Ok(f(vendor
                    .as_ref()
                    .map_or(VendorOf::ROOT, |v| VendorOf {
                        id: &v.id,
                        namespace: &v.namespace,
                        runtime: None,
                    })
                    .with_runtime(runtime)))
            }
            (Vendors::OnDisk { runtime }, None) => Ok(f(VendorOf::ROOT.with_runtime(runtime))),
        }
    }
}

/// Reads the v2 feature `id` from its directory `dir`, which is `id` below
/// the vendor tree; its vendor (for the enable symbol) comes from `vendors`,
/// what its Rust sources state from the source facts `facts` of that tree.
pub fn read_dir(
    dir: &std::path::Path,
    id: &str,
    vendors: Vendors<'_>,
    facts: &FeatureFacts,
) -> anyhow::Result<DirFeature> {
    use anyhow::Context;
    let mut paths = Vec::new();
    walk_files(dir, "", &mut paths)?;
    paths.sort();
    let mut texts = std::collections::BTreeMap::new();
    for &name in V2_FILES {
        if paths.iter().any(|p| p == name) {
            let path = dir.join(name);
            let text =
                std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            texts.insert(
                name.to_string(),
                definition_text(name, text)
                    .with_context(|| format!("cannot read {}", path.display()))?,
            );
        }
    }
    let indexed = IndexedFeature {
        id: id.to_string(),
        texts,
        paths,
        aliases: Vec::new(),
        visibility: None,
        facts: FactState::ready(facts.clone()),
    };
    let mut problems = Vec::new();
    let mut vendor_id = String::new();
    let mut parsed = vendors.of(dir.ancestors().nth(id.split('/').count()), id, |vendor| {
        vendor_id = vendor.id.to_string();
        parse(&indexed, vendor, &mut problems)
    })??;
    // Decoded as the checker decodes the indexed files, so that both derive
    // the same values from a file that is not UTF-8.
    let read = |path: &str| {
        std::fs::read(dir.join(path))
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    };
    parse_glue(&indexed, &mut parsed, &mut problems, read)?;
    parse_bindgen(&indexed, &mut parsed, &mut problems, read)?;
    parse_params(&indexed, &mut parsed, &mut problems, read)?;
    parse_modinfo(&indexed, &mut parsed, &mut problems, read)?;
    parse_basis(&indexed, &mut parsed, &mut problems, read);
    Ok(DirFeature {
        indexed,
        parsed,
        problems,
        vendor: vendor_id,
    })
}

/// The options of feature `id` below the vendor tree `root` of `vendors`,
/// for their symbols, which are derived; the enable type a placeholder. `None` when the feature or its `config.toml` is absent.
pub fn symbols_on_disk(
    root: &std::path::Path,
    id: &str,
    vendors: Vendors<'_>,
) -> anyhow::Result<Option<Options>> {
    use anyhow::Context;
    let dir = root.join(id);
    let exists = match vendors {
        Vendors::OnDisk { .. } => dir.join(MANIFEST_FILE).is_file(),
        Vendors::Indexed(index) => index.features.contains_key(id),
    };
    let path = dir.join(CONFIG_FILE);
    if !exists || !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let defaults = vendors.of(Some(root), id, |vendor| EnableDefaults {
        kind: Some(options::OptionType::Bool),
        ..enable_defaults(id, None, vendor)
    })?;
    let options = Options::parse_with(&text, &defaults)
        .map_err(|err| anyhow::anyhow!("{id}/{CONFIG_FILE}: {}", err.0))?;
    Ok(Some(options))
}

/// The enable symbol of feature `id` below the vendor tree `root` (see
/// [`symbols_on_disk`]); `None` without `config.toml` or enable option.
pub fn enable_symbol_on_disk(
    root: &std::path::Path,
    id: &str,
    vendors: Vendors<'_>,
) -> anyhow::Result<Option<String>> {
    Ok(symbols_on_disk(root, id, vendors)?.and_then(|o| o.get("enable").map(|o| o.symbol.clone())))
}

/// The `build.toml` of the feature in `dir` (empty when there is none)
/// with its derived objects, for the gates that read only the objects
/// (the flags that the Rust runtime gives are left out); what its Rust
/// sources state comes from the source facts `facts` of the tree that
/// holds `dir`.
pub fn read_build(dir: &std::path::Path, facts: &FeatureFacts) -> anyhow::Result<BuildSpec> {
    use anyhow::Context;
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut paths = Vec::new();
    walk_files(dir, "", &mut paths)?;
    paths.sort();
    let path = dir.join(BUILD_FILE);
    let text = if path.is_file() {
        Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?,
        )
    } else {
        None
    };
    let mut build = BuildSpec::parse(text.as_deref().unwrap_or_default())
        .map_err(|(message, _)| anyhow::anyhow!("{}: {message}", path.display()))?;
    let source = facts.derivation(&paths)?;
    let mut derivation = derive::Derivation::default();
    derive::build(
        &name,
        &paths,
        &mut build,
        text.as_deref(),
        &source,
        None,
        &mut derivation,
    );
    if let Some(error) = derivation
        .problems
        .iter()
        .find(|p| p.level == crate::build::problem::Level::Error)
    {
        anyhow::bail!("{}: {}", path.display(), error.message);
    }
    if build.has_glue() {
        glue_text(dir, facts)?;
    }
    let problems = glue_scan::derive_from(&name, &paths, &mut build, facts, |path| {
        std::fs::read_to_string(dir.join(path)).ok()
    })?;
    if let Some(problem) = problems.first() {
        anyhow::bail!(
            "{}{}: {}",
            dir.join(&problem.file).display(),
            problem.line.map(|l| format!(":{l}")).unwrap_or_default(),
            problem.message
        );
    }
    Ok(build)
}

/// That every Rust file that a glue root of the facts `facts` of the
/// feature in `dir` reaches was read as UTF-8 text: the glue of a file
/// that was not would be left out. An error with the first such file in
/// path order.
fn glue_text(dir: &std::path::Path, facts: &FeatureFacts) -> anyhow::Result<()> {
    let crates = facts.crates()?;
    let mut files: Vec<&String> = facts
        .glue()?
        .roots
        .iter()
        .filter_map(|scan| crates.roots.iter().find(|c| c.root == scan.root))
        .flat_map(|krate| &krate.files)
        .collect();
    files.sort();
    let unreadable = files
        .into_iter()
        .find_map(|file| Some((file, facts.copy.text_error(file)?)));
    if let Some((file, why)) = unreadable {
        anyhow::bail!("cannot read {}: {why}", dir.join(file).display());
    }
    Ok(())
}

/// The `build.toml` of the feature in `dir` (empty when there is none)
/// with its derived objects, which do not depend on its sources' facts;
/// unlike [`read_build`], the objects are left unnamed by module macros and
/// without their glue.
pub fn read_objects(dir: &std::path::Path) -> anyhow::Result<BuildSpec> {
    use anyhow::Context;
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut paths = Vec::new();
    walk_files(dir, "", &mut paths)?;
    paths.sort();
    let path = dir.join(BUILD_FILE);
    let text = if path.is_file() {
        Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?,
        )
    } else {
        None
    };
    crate::plugin::scan_facts::unit_spec(&name, &paths, text.as_deref())
        .with_context(|| format!("{} does not parse", path.display()))
}

/// The nearest `vendor.toml` of feature `id` below the vendor tree `root`:
/// in a directory of the ID (the longest first), else at the root.
fn vendor_on_disk(
    root: &std::path::Path,
    id: &str,
) -> anyhow::Result<Option<crate::build::vendor_manifest::VendorManifest>> {
    use crate::build::vendor_manifest::{VENDOR_FILE, VendorManifest};
    let segments: Vec<&str> = id.split('/').collect();
    for depth in (0..=segments.len()).rev() {
        let path = root.join(segments[..depth].join("/")).join(VENDOR_FILE);
        if path.is_file() {
            let text = std::fs::read_to_string(&path)?;
            let manifest = VendorManifest::parse(&text)
                .map_err(|errors| anyhow::anyhow!("{}: {}", path.display(), errors.join("; ")))?;
            return Ok(Some(manifest));
        }
    }
    Ok(None)
}

pub(crate) fn walk_files(
    root: &std::path::Path,
    relative: &str,
    out: &mut Vec<String>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let dir = root.join(relative);
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if entry.file_type()?.is_dir() {
            walk_files(root, &path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::facts::recorded;

    #[test]
    fn nul_parameter_descriptions_are_rejected_at_their_declarations() {
        let mut parsed = ParsedFeature {
            id: "demo".into(),
            manifest: Some(Manifest::parse("name = 'demo'\n[origin]\nkind = 'original'\n").unwrap()),
            build: Some(BuildSpec::parse(
                "[[object]]\nname = 'demo'\nsources = ['main.rs', 'demo.c']\nwhen = 'enable'\nglue = true\n",
            ).unwrap()),
            ..Default::default()
        };
        let files = [
            (
                "demo.c",
                r#"static int limit;
module_param(limit, int, 0444);
MODULE_PARM_DESC(limit, "limit" "\0tail");
"#,
            ),
            (
                "main.rs",
                r#"lunar::params! {
    COUNT: i32 { default: 1, perm: 0o000, description: "count\u{0}tail" },
    LEVEL: i32 { prefix: demo, perm: read_only, description: "level\0tail" },
    VALID: i32 { prefix: demo, perm: read_only, description: "backslash: \\0" },
}
"#,
            ),
        ];
        let build = parsed.build.as_ref();
        let feature = IndexedFeature {
            id: "demo".into(),
            texts: Default::default(),
            paths: vec!["demo.c".into(), "main.rs".into()],
            aliases: Vec::new(),
            visibility: None,
            facts: FactState::ready(crate::build::facts::recorded::facts(&files, build)),
        };
        let read = |path: &str| {
            files
                .iter()
                .find(|(name, _)| *name == path)
                .map(|(_, text)| text.to_string())
        };
        let mut problems = Vec::new();
        parse_glue(&feature, &mut parsed, &mut problems, read).unwrap();
        parse_params(&feature, &mut parsed, &mut problems, read).unwrap();
        let mut locations = problems
            .iter()
            .map(|problem| {
                assert_eq!(problem.code, codes::E_PARAM, "{problem:?}");
                assert!(
                    problem.message.contains("description may not contain NUL"),
                    "{problem:?}"
                );
                (problem.file.as_str(), problem.line)
            })
            .collect::<Vec<_>>();
        locations.sort_unstable();
        assert_eq!(
            locations,
            [
                ("demo/demo.c", Some(3)),
                ("demo/main.rs", Some(2)),
                ("demo/main.rs", Some(3))
            ]
        );
        let params = &parsed.manifest.unwrap().params;
        assert_eq!(params["limit"].get_ref().description, None);
        assert_eq!(params["count"].get_ref().description, None);
        assert_eq!(params["level"].get_ref().description, None);
        assert_eq!(
            params["valid"].get_ref().description.as_deref(),
            Some("backslash: \\0")
        );
    }

    /// The `[rust.bindgen]` names derived for a feature whose `build.toml` is
    /// `build`, with its problems.
    #[test]
    fn a_glue_source_that_is_not_utf8_fails_the_build_description() {
        use lunar_plugin_api::scan::{CrateFiles, GlueScan, GlueScans, RustCrates};
        /// What reading bytes that are not UTF-8 as text gives.
        const NOT_UTF8: &str = "stream did not contain valid UTF-8";
        let dir = std::env::temp_dir().join(format!("lunar-glue-text-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(BUILD_FILE),
            "[[object]]\nname = 'demo'\nsources = ['main.rs', 'demo.c']\nwhen = 'enable'\nglue = true\n",
        )
        .unwrap();
        std::fs::write(dir.join("main.rs"), "mod b;\n").unwrap();
        std::fs::write(dir.join("b.rs"), [0xff, b'\n']).unwrap();
        std::fs::write(dir.join("demo.c"), "int x;\n").unwrap();
        let mut facts = FeatureFacts {
            crates: Ok(RustCrates {
                roots: vec![CrateFiles {
                    root: "main.rs".to_string(),
                    files: vec!["main.rs".to_string(), "b.rs".to_string()],
                }],
            }),
            glue: Ok(GlueScans {
                roots: vec![GlueScan {
                    root: "main.rs".to_string(),
                    ..GlueScan::default()
                }],
                unqualified: Vec::new(),
            }),
            ..FeatureFacts::default()
        };
        facts
            .copy
            .not_utf8
            .insert("b.rs".to_string(), NOT_UTF8.to_string());
        let err = read_build(&dir, &facts).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!("cannot read {}: {NOT_UTF8}", dir.join("b.rs").display())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn bindgen_of(build: &str) -> (bindgen_names::HeaderNames, Vec<Problem>, ParsedFeature) {
        let id: String = "demo".into();
        let mut parsed = ParsedFeature {
            id: id.clone(),
            build: Some(BuildSpec::parse(build).unwrap()),
            ..Default::default()
        };
        let read = |path: &str| {
            Some(
                match path {
                    "abi/kernel-types.txt" => {
                        "# @generated by lunar; run \"lunar build --bless\" to regenerate\nandroid16-6.12\tgrp_kind\n"
                    }
                    "ffi/abi.h" => "int abi_read(void);\nstruct abi_state { int x; };\n",
                    "private.h" => "struct private_rq { int y; };\n",
                    "ffi/mod.rs" => {
                        "mod generated {\n include!(\"ffi_bindings.rs\");\n}\n\
                         pub(crate) fn f(s: *mut generated::abi_state) -> u32 {\n \
                         unsafe { generated::lookup(generated::abi_read()) + generated::jiffies \
                         + generated::grp_kind_LOW + generated::rust_side() }\n}\n\
                         fn rust_side() -> u32 { 0 }\n\
                         fn g(r: *mut generated::private_rq) {}\n"
                    }
                    "main.rs" => "mod ffi;\n",
                    _ => return None,
                }
                .into(),
            )
        };
        let rust: Vec<(&str, String)> = ["ffi/mod.rs", "main.rs"]
            .into_iter()
            .map(|path| (path, read(path).unwrap()))
            .collect();
        let rust: Vec<(&str, &str)> = rust
            .iter()
            .map(|(path, text)| (*path, text.as_str()))
            .collect();
        let feature = IndexedFeature {
            id: id.clone(),
            texts: [(BUILD_FILE.to_string(), build.to_string())].into(),
            paths: vec![
                "abi/kernel-types.txt".into(),
                "ffi/abi.h".into(),
                "ffi/mod.rs".into(),
                "main.rs".into(),
                "private.h".into(),
            ],
            aliases: Vec::new(),
            visibility: None,
            facts: FactState::ready(recorded::facts(&rust, parsed.build.as_ref())),
        };
        let mut problems = Vec::new();
        parse_bindgen(&feature, &mut parsed, &mut problems, read).unwrap();
        let derived = parsed
            .build
            .as_ref()
            .and_then(|b| b.rust.as_ref())
            .and_then(|r| r.bindgen.as_ref())
            .unwrap()
            .derived
            .clone();
        (derived, problems, parsed)
    }

    #[test]
    fn bindgen_variables_and_functions_come_from_the_rust_uses() {
        let written = "[rust]\nbindgen = { header = \"ffi/abi.h\", allowlist_file = [\"ffi/abi.h\"], functions = [\n  \"lookup\",\n  \"kept\",\n], vars = [\"jiffies\"] }\n";
        let (derived, problems, parsed) = bindgen_of(written);
        // Called: a function; read: a variable or a function pointer, so both.
        assert_eq!(derived.functions, ["jiffies", "lookup"]);
        assert_eq!(derived.vars, ["jiffies"]);
        assert!(derived.types.is_empty());
        // The header's own names, its types, the golden's types and their enum
        // constants, and Rust's own functions are not derived.
        let found: Vec<(&str, Option<usize>, &str)> = problems
            .iter()
            .map(|p| (p.code, p.line, p.message.as_str()))
            .collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].0, codes::W_REDUNDANT);
        assert_eq!(found[0].1, Some(5));
        assert!(
            found[0].2.contains("`rust.bindgen.vars: jiffies`"),
            "{found:?}"
        );
        assert_eq!(found[1].1, Some(3));
        assert!(
            found[1].2.contains("`rust.bindgen.functions: lookup`"),
            "{found:?}"
        );
        let fields: Vec<(&str, &str)> = parsed
            .derived
            .iter()
            .map(|f| (f.key.as_str(), f.value.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("rust.bindgen.vars", "jiffies"),
                ("rust.bindgen.functions", "jiffies, lookup")
            ]
        );
        // Left out, the same names are derived and nothing is reported; a
        // written name that is not derived stays written.
        let (left_out, problems, _) = bindgen_of(
            "[rust]\nbindgen = { header = \"ffi/abi.h\", allowlist_file = [\"ffi/abi.h\"], functions = [\"kept\"] }\n",
        );
        assert_eq!(left_out, derived);
        assert!(problems.is_empty(), "{problems:?}");
        // A called name is no derived variable: written in vars it stays.
        let (_, problems, _) = bindgen_of(
            "[rust]\nbindgen = { header = \"ffi/abi.h\", allowlist_file = [\"ffi/abi.h\"], vars = [\"lookup\"] }\n",
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn replaces_true_without_build_is_unresolved() {
        let manifest = Manifest::parse(include_str!(
            "../../../../../tests/fixtures/vendor-v2/drivers/block/zram/tiered/manifest.toml"
        ))
        .unwrap();
        let mut parsed = ParsedFeature {
            manifest: Some(manifest),
            ..Default::default()
        };
        assert!(parsed.replaces_unresolved());
        assert!(parsed.replaced_modules().is_empty());
        parsed.build = Some(BuildSpec::default());
        assert!(!parsed.replaces_unresolved());
    }

    #[test]
    fn symbols_on_disk_reads_only_features_with_a_manifest() {
        let root = std::env::temp_dir().join(format!("lunar-stray-config-{}", std::process::id()));
        let dir = root.join("oems/beta/stray");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CONFIG_FILE), "[enable]\n").unwrap();
        let symbol = || {
            enable_symbol_on_disk(&root, "oems/beta/stray", Vendors::OnDisk { runtime: None })
                .unwrap()
        };
        assert_eq!(symbol(), None);
        std::fs::write(dir.join(MANIFEST_FILE), "name = 'stray'\n").unwrap();
        assert_eq!(symbol().as_deref(), Some("LUNAR_OEMS_BETA_STRAY"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
