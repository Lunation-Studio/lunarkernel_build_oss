// SPDX-License-Identifier: Apache-2.0
//! Native C exports: conservative source declarations, generated wrappers, and the
//! judgment of the export records, export markers and glue kCFI readings that the runtime
//! provider's plugin reads in the objects of a build.
use crate::allow::CDataPin;
use crate::build::facts::{FeatureFacts, parsed};
use crate::build::manifest::BuildSpec;
use crate::build::manifest::objects::{
    GlueArg, GlueEntry, HELPER_BINDGEN_HEADER, Helper, Object as BuildObject, ObjectGlue,
    ObjectGlueExt, array_extent, stem,
};
use crate::build::manifest::render::V2Feature;
use crate::build::rust_runtime;
use crate::config::FeatureMode;
use crate::infra::error::{ErrorDetails, ErrorExt};
use crate::kmi::pins::FeaturePins;
use anyhow::{Context, Result, bail, ensure};
use lunar_plugin_api::generate::{GlueRequest, HelperHeader, NativeExport, NativeRequest};
use lunar_plugin_api::inspect::{
    ExportMarkers, ExportRecords, Generated, GlueKcfi, GlueOwner, InspectFacts,
};
use lunar_plugin_api::scan::{
    ExportFile, ExportItem, ExportRoot, ExportSignature, ExportVar, HeaderFile, RustCrates,
    RustParam,
};
use lunar_plugin_api::{Fact, Failure};
use object::{Object, ObjectSection, ObjectSymbol};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const EXPECTED: &str = "abi/expected-exports.symvers";
/// A native export as its source declares it, before the derivation.
use lunar_plugin_api::scan::Declared;
/// A native export: its identity and canonical Rust signature, the C prototype derived from
/// that signature and the Rust types of the generated ABI assertion.
pub use lunar_plugin_api::scan::Export;

fn ident(s: &str) -> bool {
    !s.is_empty()
        && !s.as_bytes()[0].is_ascii_digit()
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The source facts of a feature with its files named as the directory `dir` names them:
/// a staged directory names each renamed Rust root by its staged name, the facts by its
/// name in the vendor tree.
struct DirFacts<'a> {
    dir: &'a Path,
    facts: &'a FeatureFacts,
    /// The vendor name and the name in `dir` of each renamed Rust root.
    renames: &'a [(String, String)],
    /// Whether `dir` holds the files below `patches/`, which staging leaves out.
    patches: bool,
}

impl DirFacts<'_> {
    /// The name in `dir` of the file that the facts name `path`; `None` when `dir` does not
    /// hold it.
    fn name(&self, path: &str) -> Option<String> {
        if !self.patches && path.starts_with("patches/") {
            return None;
        }
        let name = self
            .renames
            .iter()
            .find(|(from, _)| from == path)
            .map_or(path, |(_, to)| to.as_str());
        Some(name.to_string())
    }

    /// The name in the facts of the file `name` of `dir`.
    fn path(&self, name: &str) -> String {
        self.renames
            .iter()
            .find(|(_, to)| to == name)
            .map_or(name, |(from, _)| from.as_str())
            .to_string()
    }

    /// The Rust files of `dir`, each with its name there and in the facts, in path order.
    fn rust_paths(&self) -> Result<Vec<(String, String)>> {
        let copy = &self.facts.copy;
        let unread = copy
            .errors
            .keys()
            .chain(copy.not_utf8.keys())
            .filter(|path| path.ends_with(".rs"));
        let mut files: Vec<(String, String)> = self
            .facts
            .native_exports()?
            .files
            .iter()
            .map(|file| &file.path)
            .chain(unread)
            .filter_map(|path| Some((self.name(path)?, path.clone())))
            .collect();
        files.sort_by(|a, b| Path::new(&a.0).cmp(Path::new(&b.0)));
        files.dedup();
        Ok(files)
    }

    /// [`DirFacts::rust_paths`], and an error for the first file that cannot be read as
    /// text: each was read before any was scanned.
    fn rust_files(&self) -> Result<Vec<(String, String)>> {
        let files = self.rust_paths()?;
        for (_, path) in &files {
            if let Some(error) = self.facts.copy.text_error(path) {
                bail!("{error}");
            }
        }
        Ok(files)
    }

    /// The export facts of the Rust file that the facts name `path`.
    fn exports_of(&self, path: &str) -> Result<&ExportFile> {
        self.facts
            .native_exports()?
            .files
            .iter()
            .find(|file| file.path == path)
            .with_context(|| format!("lunar bug: the scan has no export facts of {path}"))
    }

    /// The `lunar::export_headers!` facts of the Rust file that the facts name `path`.
    fn headers_of(&self, path: &str) -> Result<&HeaderFile> {
        self.facts
            .header_refs()?
            .files
            .iter()
            .find(|file| file.path == path)
            .with_context(|| format!("lunar bug: the scan has no header facts of {path}"))
    }
}

/// The native export declarations of the export facts `file`; legacy `#[c_header]` bridges
/// declare none, but one that lunar does not accept is an error.
fn declared_in(file: &ExportFile) -> Result<Vec<Declared>> {
    let mut result = Vec::new();
    for item in &file.items {
        match item {
            ExportItem::Native { declared } => result.push(parsed(declared)?.clone()),
            ExportItem::Bridge {
                invalid: Some(why), ..
            } => bail!("{why}"),
            ExportItem::Bridge { .. } => {}
        }
    }
    Ok(result)
}

/// The native export declarations of each Rust file of `src`, keyed by its name in the
/// directory; a name may be declared once in the whole feature.
fn scan_files(src: &DirFacts<'_>) -> Result<BTreeMap<String, BTreeMap<String, Declared>>> {
    let mut names = BTreeSet::new();
    let mut result = BTreeMap::new();
    for (relative, path) in src.rust_files()? {
        let file = src.exports_of(&path)?;
        let mut exports = BTreeMap::new();
        for e in declared_in(file)
            .with_context(|| format!("scan {}", src.dir.join(&relative).display()))?
        {
            ensure!(
                names.insert(e.name.clone()),
                "duplicate native export {}",
                e.name
            );
            exports.insert(e.name.clone(), e);
        }
        result.insert(relative, exports);
    }
    Ok(result)
}

/// The C type token of the storage of each Rust type that `lunar::export_var!` takes.
fn var_c_type(rust: &str) -> Option<&'static str> {
    Some(match rust {
        "bool" => "bool",
        "i32" => "int",
        "u32" => "uint",
        "isize" => "long",
        "usize" => "ulong",
        _ => return None,
    })
}

/// The size on arm64 of the C storage of the type token `c` ([`var_c_type`]).
fn var_size(c: &str) -> u64 {
    match c {
        "bool" => 1,
        "int" | "uint" => 4,
        _ => 8,
    }
}

/// Whether `text` is a C initializer of the type token `c` as the facts write it: `true`
/// or `false` for `bool`, else a decimal integer without leading zeros in its range.
fn var_default_fits(c: &str, text: &str) -> bool {
    if c == "bool" {
        return matches!(text, "true" | "false");
    }
    let Ok(value) = text.parse::<i128>() else {
        return false;
    };
    value.to_string() == text
        && match c {
            "int" => i32::try_from(value).is_ok(),
            "uint" => u32::try_from(value).is_ok(),
            "long" => i64::try_from(value).is_ok(),
            "ulong" => u64::try_from(value).is_ok(),
            _ => false,
        }
}

/// Checks a `lunar::export_var!` entry as the plugin read it: what the generated C
/// definition takes from it must be a C name, a storage type of its Rust type, a namespace,
/// a CRC and an initializer.
fn check_var(var: &ExportVar) -> Result<()> {
    let name = &var.symbol;
    ensure!(ident(name), "invalid export_var! symbol {name:?}");
    ensure!(
        var_c_type(&var.rust) == Some(var.c.as_str()),
        "{name}: export_var! type {:?} with C storage type {:?}; the types are bool, i32, u32, isize and usize",
        var.rust,
        var.c
    );
    ensure!(
        var.namespace.is_empty() || ident(&var.namespace),
        "{name}: invalid export_var! namespace {:?}",
        var.namespace
    );
    ensure!(
        var.pin.is_empty() || crate::allow::is_crc(&var.pin),
        "{name}: invalid export_var! crc_pin {:?}; write 0x and eight lowercase hex digits",
        var.pin
    );
    if let Some(default) = &var.default {
        ensure!(
            var_default_fits(&var.c, default),
            "{name}: invalid export_var! default {default:?} for C type {}",
            var.c
        );
    }
    Ok(())
}

/// The `lunar::export_var!` entries of each Rust file of `src` that has one and that a Rust
/// root of the feature reaches, keyed by its name in the directory and then by symbol; a name
/// may be declared once in the whole feature, as a variable or as one of the native exports
/// `functions` ([`scan_files`]). A file that no Rust root reaches is not compiled, such as a
/// compile-fail fixture, and declares nothing.
fn scan_vars(
    src: &DirFacts<'_>,
    functions: &BTreeMap<String, BTreeMap<String, Declared>>,
) -> Result<BTreeMap<String, BTreeMap<String, ExportVar>>> {
    let mut names: BTreeSet<String> = functions.values().flat_map(|f| f.keys()).cloned().collect();
    let mut result = BTreeMap::new();
    let mut reached: Option<BTreeSet<&str>> = None;
    for (relative, path) in src.rust_files()? {
        let file = src.exports_of(&path)?;
        if file.vars.is_empty() {
            continue;
        }
        if reached.is_none() {
            let crates = src.facts.crates()?;
            reached = Some(
                crates
                    .roots
                    .iter()
                    .flat_map(|krate| krate.files.iter().map(String::as_str))
                    .collect(),
            );
        }
        if !reached
            .as_ref()
            .is_some_and(|reached| reached.contains(path.as_str()))
        {
            continue;
        }
        let mut vars = BTreeMap::new();
        for site in &file.vars {
            let at = || format!("scan {}:{}", src.dir.join(&relative).display(), site.line);
            let var = parsed(&site.var).with_context(at)?;
            check_var(var).with_context(at)?;
            ensure!(
                names.insert(var.symbol.clone()),
                "duplicate native export {}",
                var.symbol
            );
            vars.insert(var.symbol.clone(), var.clone());
        }
        if !vars.is_empty() {
            result.insert(relative, vars);
        }
    }
    Ok(result)
}

/// Every `lunar::export_var!` entry of `vars` ([`scan_vars`]), keyed by symbol.
fn all_vars(vars: &BTreeMap<String, BTreeMap<String, ExportVar>>) -> BTreeMap<String, ExportVar> {
    vars.values()
        .flatten()
        .map(|(name, var)| (name.clone(), var.clone()))
        .collect()
}

/// The `lunar::export_headers!` invocations of each Rust file of `src` that has one.
fn header_sites(src: &DirFacts<'_>) -> Result<BTreeMap<String, Vec<Vec<String>>>> {
    let mut result = BTreeMap::new();
    for (relative, path) in src.rust_files()? {
        let file = src.headers_of(&path)?;
        let lists = parsed(&file.lists)
            .with_context(|| format!("scan {}", src.dir.join(&relative).display()))?;
        if !lists.is_empty() {
            let sites = lists
                .iter()
                .map(|list| list.iter().map(|r| r.header.clone()).collect())
                .collect();
            result.insert(relative, sites);
        }
    }
    Ok(result)
}

/// The headers of each Rust root that exports natively (`owners`, [`export_owners`]):
/// the one `export_headers!` of that root, from `sites` ([`header_sites`]). One in any
/// other file is an error. `krate` is the runtime's first crate, for messages.
fn root_headers(
    sites: BTreeMap<String, Vec<Vec<String>>>,
    owners: &BTreeMap<String, (usize, &str)>,
    krate: Option<&str>,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut result = BTreeMap::new();
    let headers = rust_runtime::item(krate, "export_headers!");
    for (file, mut lists) in sites {
        ensure!(
            owners.values().any(|(_, root)| *root == file),
            "{file}: {headers} belongs in the Rust root of an object with native exports"
        );
        ensure!(lists.len() == 1, "{file}: one {headers} per Rust root");
        result.insert(file, lists.pop().expect("one list"));
    }
    Ok(result)
}

/// Every native export declaration of `files`, keyed by name.
fn all_declared(
    files: &BTreeMap<String, BTreeMap<String, Declared>>,
) -> BTreeMap<String, Declared> {
    files
        .values()
        .flatten()
        .map(|(name, e)| (name.clone(), e.clone()))
        .collect()
}

/// The `#[crc_pin]` of each declaration of `declared`, empty for an unpinned one.
fn declared_pins(declared: &BTreeMap<String, Declared>) -> BTreeMap<String, String> {
    declared
        .iter()
        .map(|(name, e)| (name.clone(), e.pin.clone()))
        .collect()
}

/// The CRC pins that a feature declares in its sources ([`declared_crc_pins`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredPins {
    /// The `#[crc_pin]` of each pinned native function export, which a `crc-pin` entry
    /// approves.
    pub functions: BTreeMap<String, String>,
    /// The `crc_pin` of each `lunar::export_var!` entry, empty for an unpinned one; a
    /// `c-data-export` entry approves a pinned one.
    pub vars: BTreeMap<String, String>,
}

/// The `#[crc_pin]` values of the native exports and the `crc_pin` values of the
/// `lunar::export_var!` entries that the feature in the vendor directory `source` declares,
/// by its source facts `facts`, for `lunar check --all`; `None` when its
/// declarations cannot be read (the vendor section reports why). An error when a kind of
/// the facts was not read: the facts then say nothing about what the feature declares.
pub fn declared_crc_pins(source: &Path, facts: &FeatureFacts) -> Result<Option<DeclaredPins>> {
    let Ok(spec) = crate::build::manifest::read_objects(source) else {
        return Ok(None);
    };
    if spec.has_object_glue() {
        return Ok(Some(DeclaredPins::default()));
    }
    let src = DirFacts {
        dir: source,
        facts,
        renames: &[],
        patches: true,
    };
    let files = match scan_files(&src) {
        Ok(files) => files,
        Err(err) if crate::build::facts::is_unread(&err) => return Err(err),
        Err(_) => return Ok(None),
    };
    let vars = match scan_vars(&src, &files) {
        Ok(vars) => vars,
        Err(err) if crate::build::facts::is_unread(&err) => return Err(err),
        Err(_) => return Ok(None),
    };
    Ok(Some(DeclaredPins {
        functions: declared_pins(&all_declared(&files))
            .into_iter()
            .filter(|(_, pin)| !pin.is_empty())
            .collect(),
        vars: all_vars(&vars)
            .into_iter()
            .map(|(name, var)| (name, var.pin))
            .collect(),
    }))
}

/// The facts of the Rust root of `spec` named `root`; `path` gives its name in `facts`.
fn root_facts<'a>(
    facts: &'a FeatureFacts,
    root: &str,
    path: &dyn Fn(&str) -> String,
) -> Result<&'a ExportRoot> {
    let path = path(root);
    facts
        .native_exports()?
        .roots
        .iter()
        .find(|found| found.root == path)
        .with_context(|| format!("lunar bug: the scan has no facts of the Rust root {path}"))
}

/// The native exports of `declared`, each as the facts `facts` derive it in the names of
/// the Rust root that owns it (`owners`, [`export_owners`]); `path` gives the name of a
/// root in `facts`.
fn derive_exports(
    declared: &BTreeMap<String, Declared>,
    owners: &BTreeMap<String, (usize, &str)>,
    facts: &FeatureFacts,
    path: &dyn Fn(&str) -> String,
) -> Result<BTreeMap<String, Export>> {
    declared
        .keys()
        .map(|name| {
            let (_, root) = owners[name];
            let derived = root_facts(facts, root, path)?
                .exports
                .iter()
                .find(|derived| derived.name == *name)
                .with_context(|| {
                    format!("lunar bug: the scan did not derive {name} in the Rust root {root}")
                })?;
            let export = parsed(&derived.export)
                .with_context(|| format!("native export {name} in the Rust root {root}"))?;
            Ok((name.clone(), export.clone()))
        })
        .collect()
}

/// The Rust roots of `spec`: every `.rs` source, with the index of its object.
fn rust_roots(spec: &BuildSpec) -> Vec<(usize, &str)> {
    spec.object
        .iter()
        .enumerate()
        .flat_map(|(index, object)| {
            object
                .get_ref()
                .all_sources()
                .filter(|source| source.ends_with(".rs"))
                .map(move |source| (index, source.as_str()))
        })
        .collect()
}

/// The object index and Rust root that compile each native export of `files`. With one
/// Rust root in the feature, that root owns every declaration. Otherwise a declaration
/// must be in the Rust root of the object that exports it, so that only exporting objects
/// get the generated export types and C definitions.
fn export_owners<'a, T>(
    spec: &'a BuildSpec,
    files: &BTreeMap<String, BTreeMap<String, T>>,
    krate: Option<&str>,
) -> Result<BTreeMap<String, (usize, &'a str)>> {
    let roots = rust_roots(spec);
    let mut owners = BTreeMap::new();
    for (file, exports) in files.iter().filter(|(_, exports)| !exports.is_empty()) {
        let owner = if let [only] = roots.as_slice() {
            *only
        } else {
            let mut matching = roots.iter().filter(|(_, root)| root == file);
            let owner = *matching.next().with_context(|| {
                format!(
                    "{file}: with several Rust roots, #[{}] must be on a function in the Rust root of the object that exports it",
                    rust_runtime::item(krate, "export")
                )
            })?;
            ensure!(
                matching.next().is_none(),
                "{file}: native exports in a Rust root shared by several objects"
            );
            owner
        };
        for name in exports.keys() {
            owners.insert(name.clone(), owner);
        }
    }
    Ok(owners)
}

/// The object index and Rust root that compile each `lunar::export_var!` entry of `vars`
/// ([`scan_vars`]): the one Rust root of the feature, or with several roots the one root
/// whose crate holds the declaring file (the crate facts of `facts`: the files that each
/// root reaches). The generated native unit of that root's object defines the C storage.
/// `spec` and the keys of `vars` name the Rust roots by their names in the directory;
/// `renames` holds the vendor name and that name of each renamed root, as the facts name
/// the files by their vendor names.
fn var_owners<'a>(
    spec: &'a BuildSpec,
    vars: &BTreeMap<String, BTreeMap<String, ExportVar>>,
    facts: &FeatureFacts,
    renames: &[(String, String)],
) -> Result<BTreeMap<String, (usize, &'a str)>> {
    let roots = rust_roots(spec);
    if vars.is_empty() {
        return Ok(BTreeMap::new());
    }
    let krate = facts.runtime_crate.as_deref();
    let crates: &RustCrates = if roots.len() > 1 {
        facts.crates()?
    } else {
        &RustCrates { roots: Vec::new() }
    };
    let vendor = |name: &str| {
        renames
            .iter()
            .find(|(_, to)| to == name)
            .map_or(name, |(from, _)| from.as_str())
            .to_string()
    };
    let item = rust_runtime::item(krate, "export_var!");
    let mut owners = BTreeMap::new();
    for (file, entries) in vars {
        let owner = if let [only] = roots.as_slice() {
            *only
        } else {
            let declaring = vendor(file);
            let reaching: Vec<(usize, &str)> = roots
                .iter()
                .filter(|(_, root)| {
                    let root = vendor(root);
                    crates
                        .roots
                        .iter()
                        .find(|krate| krate.root == root)
                        .is_some_and(|krate| krate.files.contains(&declaring))
                })
                .copied()
                .collect();
            match reaching.as_slice() {
                [only] => *only,
                [] => bail!(
                    "{file}: with several Rust roots, {item} must be in a file that the Rust root of the exporting object reaches, and no Rust root reaches this one"
                ),
                [(_, first), rest @ ..] if rest.iter().all(|(_, root)| root == first) => {
                    bail!("{file}: native exports in a Rust root shared by several objects")
                }
                _ => {
                    let names: Vec<String> =
                        reaching.iter().map(|(_, root)| vendor(root)).collect();
                    bail!(
                        "{file}: {item} in a file that several Rust roots reach ({}); declare it in a file that only the Rust root of the exporting object reaches",
                        names.join(", ")
                    )
                }
            }
        };
        for name in entries.keys() {
            owners.insert(name.clone(), owner);
        }
    }
    Ok(owners)
}

/// `baseline` without the rows of the `lunar::export_var!` entries `vars`, each held
/// against its row: the export kind and namespace it declares and, when it is pinned, its
/// CRC and the stock kind and namespace that the old C data path applied to an approved
/// C data export (GPL, no namespace; [`native_baseline`]). The CRC of an unpinned entry is
/// the committed row's, checked after the build.
fn without_vars(
    vars: &BTreeMap<String, ExportVar>,
    mut baseline: BTreeMap<String, crate::kmi::Export>,
) -> Result<BTreeMap<String, crate::kmi::Export>> {
    for (name, var) in vars {
        let row = baseline.remove(name).with_context(|| {
            format!("{name}: the committed export baseline has no row of this export_var! entry")
        })?;
        ensure!(
            row.kind == export_kind(var.gpl) && row.namespace == var.namespace,
            "{name}: GPL/namespace mismatch against committed baseline"
        );
        if var.pin.is_empty() {
            continue;
        }
        ensure!(
            row.crc == var.pin,
            "{name}: crc_pin {} differs from the committed baseline ({})",
            var.pin,
            row.crc
        );
        ensure!(
            row.kind == "EXPORT_SYMBOL_GPL" && row.namespace.is_empty(),
            "{name}: C data baseline differs from the approved stock ABI; a pinned export_var! entry is gpl: true without a namespace"
        );
    }
    Ok(baseline)
}

/// The `#[crc_pin]` of each native export of a feature against the `crc-pin` entry its
/// vendor approves for it: a pinned export needs the same value there, an unpinned one no
/// value, and the entry names no other symbol. An entry of another feature never counts.
fn approve_pins(exports: &BTreeMap<String, String>, pins: &FeaturePins) -> Result<()> {
    for (name, pin) in exports {
        match pins.crc.get(name) {
            Some(crc) => ensure!(
                pin == crc,
                "{name}: crc_pin {pin:?} differs from the crc-pin entry of the vendor's allow/ ({crc})"
            ),
            None => ensure!(
                pin.is_empty(),
                "{name}: crc_pin needs a crc-pin entry for the feature in its vendor's allow/"
            ),
        }
    }
    let stray: Vec<&String> = pins
        .crc
        .keys()
        .filter(|name| !exports.contains_key(*name))
        .collect();
    ensure!(
        stray.is_empty(),
        "the crc-pin entry of the vendor's allow/ names symbols that the feature does not export natively: {stray:?}"
    );
    Ok(())
}

/// Whether the `c-data-export` item `data` approves a `lunar::export_var!` entry: its
/// source is the Rust file that declares the entry. Any other item is a C data export of
/// a C source ([`c_data`]).
fn approves_var(data: &CDataPin) -> bool {
    data.source.ends_with(".rs")
}

/// The `lunar::export_var!` entries `vars` of a feature (by their files' names in the
/// directory, [`scan_vars`]; `vendor` gives a file's name in the vendor tree) against the
/// pin entries its vendor approves for it (`pins`). A pinned entry keeps a stock data
/// object, which a `c-data-export` item approves with the same CRC, the size of the
/// entry's type and the declaring file as its source; an unpinned entry has no item, a
/// `crc-pin` entry names none (it approves function exports), and each item with a Rust
/// source names a pinned entry. The stock kind and namespace are checked against the
/// committed baseline ([`without_vars`]).
fn approve_vars(
    vars: &BTreeMap<String, BTreeMap<String, ExportVar>>,
    vendor: &dyn Fn(&str) -> String,
    pins: &FeaturePins,
) -> Result<()> {
    let mut declared = BTreeSet::new();
    for (file, entries) in vars {
        let file = vendor(file);
        for (name, var) in entries {
            declared.insert(name.as_str());
            ensure!(
                !pins.crc.contains_key(name),
                "{name}: the crc-pin entry of the vendor's allow/ names this export_var! entry; crc-pin approves function exports, a pinned export_var! entry needs a c-data-export item {{ crc, size, source = {file:?} }}"
            );
            let approved = pins.c_data.get(name);
            if var.pin.is_empty() {
                ensure!(
                    approved.is_none(),
                    "{name}: the c-data-export entry of the vendor's allow/ names this export_var! entry, which has no crc_pin"
                );
                continue;
            }
            let Some(data) = approved else {
                bail!(
                    "{name}: crc_pin needs a c-data-export item {{ crc, size, source = {file:?} }} for the feature in its vendor's allow/"
                );
            };
            ensure!(
                data.crc == var.pin,
                "{name}: crc_pin {:?} differs from the c-data-export entry of the vendor's allow/ ({})",
                var.pin,
                data.crc
            );
            let size = var_size(&var.c);
            ensure!(
                data.size == size,
                "{name}: the c-data-export entry of the vendor's allow/ has size {}, but export_var! type {} has size {size}",
                data.size,
                var.rust
            );
            ensure!(
                data.source == file,
                "{name}: the c-data-export entry of the vendor's allow/ has source {:?}, but {file} declares the export_var! entry",
                data.source
            );
        }
    }
    let stray: Vec<&String> = pins
        .c_data
        .iter()
        .filter(|(name, data)| approves_var(data) && !declared.contains(name.as_str()))
        .map(|(name, _)| name)
        .collect();
    ensure!(
        stray.is_empty(),
        "the c-data-export entry of the vendor's allow/ names Rust sources for symbols that no export_var! entry of the feature declares: {stray:?}"
    );
    Ok(())
}

/// A C data object that a C source of a native-export feature defines and exports.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CData {
    name: String,
    source: String,
    size: u64,
    /// The stock CRC of a `c-data-export` entry of the vendor's `allow/`. A definition
    /// with `LUNAR_RUST_EXPORT_VAR*` has none: the committed baseline alone holds its CRC,
    /// kind and namespace.
    stock_crc: Option<String>,
}

/// The C data exports that the C sources of the objects of `spec` in `src` define with
/// `LUNAR_RUST_EXPORT_VAR*`, in source order.
fn source_c_data(src: &DirFacts<'_>, spec: &BuildSpec) -> Result<Vec<CData>> {
    let mut sources: Vec<&String> = spec
        .object
        .iter()
        .flat_map(|object| object.get_ref().all_sources())
        .filter(|source| source.ends_with(".c"))
        .collect();
    sources.sort();
    sources.dedup();
    let mut result = Vec::new();
    for source in sources {
        // A generated source is not in the vendor tree, and defines no C data.
        let path = src.path(source);
        if src.facts.copy.text_error(&path).is_some() {
            continue;
        }
        let sites = src.facts.c_data_sites()?;
        let Some(file) = sites.files.iter().find(|file| file.path == path) else {
            continue;
        };
        for site in file.sites.iter().cloned() {
            let size = site.size.with_context(|| {
                format!(
                    "{source}:{}: {}: LUNAR_RUST_EXPORT_VAR type {} is none of bool, int, uint, long and ulong",
                    site.line, site.name, site.ty
                )
            })?;
            result.push(CData {
                name: site.name,
                source: source.clone(),
                size,
                stock_crc: None,
            });
        }
    }
    Ok(result)
}

/// The C data exports of a feature: the `c-data-export` items with a C source that its
/// vendor approves for it (`pins`; an item with a Rust source approves a
/// `lunar::export_var!` entry, [`approve_vars`]), then, when the feature has `native` exports, the
/// `LUNAR_RUST_EXPORT_VAR*` definitions of the C sources of its `spec` in `src` that no
/// such entry names.
fn c_data(
    src: &DirFacts<'_>,
    spec: &BuildSpec,
    pins: &FeaturePins,
    native: bool,
) -> Result<Vec<CData>> {
    let approved = pins
        .c_data
        .iter()
        .filter(|(_, data)| !approves_var(data))
        .map(|(name, data)| {
            (
                "the c-data-export entry",
                CData {
                    name: name.clone(),
                    source: data.source.clone(),
                    size: data.size,
                    stock_crc: Some(data.crc.clone()),
                },
            )
        });
    let declared = if native {
        source_c_data(src, spec)?
    } else {
        Vec::new()
    };
    let declared = declared
        .into_iter()
        .filter(|item| !pins.c_data.contains_key(&item.name))
        .map(|item| ("LUNAR_RUST_EXPORT_VAR", item));
    let mut result: Vec<CData> = Vec::new();
    for (from, item) in approved.chain(declared) {
        ensure!(
            ident(&item.name)
                && item.size > 0
                && item.source.ends_with(".c")
                && item
                    .source
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
                && item.stock_crc.as_deref().is_none_or(crate::allow::is_crc),
            "{from}: invalid item {:?} in {:?} of size {}",
            item.name,
            item.source,
            item.size
        );
        ensure!(
            !result.iter().any(|entry| entry.name == item.name),
            "{from}: duplicate C data export {}",
            item.name
        );
        result.push(item);
    }
    Ok(result)
}

/// A C data export that a C source defines with `LUNAR_RUST_EXPORT_VAR*` keeps the CRC
/// that the build computes. One that a C source or header of the feature pins to a stock CRC
/// (`ANDROID_KABI_CRC_PIN`) keeps a stock ABI, which only a `c-data-export` entry of the
/// vendor's `allow/` approves. The files are those the manifest check scans for pins:
/// every `.c` and `.h` file of the feature directory `source` outside `patches/`,
/// without following symbolic links.
fn declared_c_data_unpinned(source: &Path, item: &CData) -> Result<()> {
    if item.stock_crc.is_some() {
        return Ok(());
    }
    let sites = crate::kmi::crc_pins::scan_dir(source)
        .with_context(|| format!("{}: cannot read the C sources", item.name))?;
    if let Some((relative, _)) = sites.iter().find(|(_, site)| site.symbol == item.name) {
        bail!(
            "{}: {relative} pins its CRC with ANDROID_KABI_CRC_PIN; a C data export with a stock CRC needs a c-data-export entry for the feature in its vendor's allow/, not LUNAR_RUST_EXPORT_VAR",
            item.name,
        );
    }
    Ok(())
}

/// The committed baseline of `feature` without its C data exports `data`, which the gate
/// checks apart from the native function exports.
fn native_baseline(
    feature: &str,
    data: &[CData],
    baseline: &BTreeMap<String, crate::kmi::Export>,
) -> Result<BTreeMap<String, crate::kmi::Export>> {
    ensure!(
        crate::config::is_feature_id(feature),
        "expected a normalized full feature ID, got {feature:?}"
    );
    let mut native = baseline.clone();
    for entry in data {
        let name = &entry.name;
        let data = native
            .remove(name)
            .with_context(|| format!("missing C data baseline {name}"))?;
        if let Some(crc) = &entry.stock_crc {
            ensure!(
                data.crc == *crc && data.kind == "EXPORT_SYMBOL_GPL" && data.namespace.is_empty(),
                "{name}: C data baseline differs from the approved stock ABI"
            );
        }
    }
    Ok(native)
}

/// The object section of the kABI rules of gendwarfksyms (`ANDROID_KABI_CRC_PIN` and
/// the others): entries of four NUL-terminated fields (version, type, target, value),
/// back to back.
const KABI_RULES_SECTION: &str = ".discard.gendwarfksyms.kabi_rules";

/// The `crc_pin` kABI rules of `object` as (target, value), which gendwarfksyms applies to
/// the exports of that object. A section it would refuse is an error here too.
fn object_crc_pins(object: &object::File<'_>) -> Result<BTreeSet<(String, String)>> {
    let Some(section) = object.section_by_name(KABI_RULES_SECTION) else {
        return Ok(BTreeSet::new());
    };
    let data = section.data()?;
    let Some(fields) = data.strip_suffix(&[0]) else {
        bail!("{KABI_RULES_SECTION}: the kABI rules are not NUL-terminated");
    };
    let fields: Vec<&[u8]> = fields.split(|&byte| byte == 0).collect();
    ensure!(
        fields.len().is_multiple_of(4),
        "{KABI_RULES_SECTION}: the kABI rules are not entries of four fields"
    );
    Ok(fields
        .chunks(4)
        .filter(|entry| entry[1] == b"crc_pin")
        .map(|entry| {
            (
                String::from_utf8_lossy(entry[2]).into_owned(),
                String::from_utf8_lossy(entry[3]).into_owned(),
            )
        })
        .collect())
}

/// The CRC of a `crc_pin` rule as the golden writes it (`0x` and eight lowercase hex
/// digits); a value that is not a hex number stays as it is, and matches no line.
fn normalized_crc(value: &str) -> String {
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .and_then(|digits| u32::from_str_radix(digits, 16).ok())
        .map_or_else(|| value.to_string(), |crc| format!("0x{crc:08x}"))
}

/// What the CRC pin gate of a feature needs of the other features planned with it.
#[derive(Debug, Clone, Default)]
pub struct PinScope {
    /// The staged directories of the other features planned in the same mode that lie
    /// below the feature's own, relative to it: their objects are theirs, and their own
    /// gate checks them.
    pub nested: Vec<PathBuf>,
    /// The features planned in the same mode that contribute sources to this one, each
    /// with its vendor directory: their objects are compiled below `contrib/<ID>/` of
    /// this feature's directory and held against their own goldens.
    pub contributors: Vec<(String, PathBuf)>,
    /// In module mode, each object that Kbuild links (`ld -r`) from parts that include
    /// a contributor's, as `<object>.o` relative to this feature's directory, with the
    /// contributors that add parts to it: the linked object carries their kABI rules
    /// too. Built-in objects are not linked, so a built-in feature has none.
    pub linked: BTreeMap<PathBuf, BTreeSet<String>>,
}

/// What [`check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Passed {
    /// The exports the gate compared.
    pub exports: usize,
    /// The objects whose `crc_pin` rules the gate read, of the feature and its
    /// contributors.
    pub pin_objects: usize,
}

/// The objects below `dir`, recursively, relative to it and in order, except those
/// below the relative directories `skip`. Symbolic links are not followed.
fn objects_below(dir: &Path, skip: &[PathBuf]) -> Result<Vec<PathBuf>> {
    fn walk(root: &Path, at: &Path, skip: &[PathBuf], found: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries = fs::read_dir(root.join(at))
            .with_context(|| format!("read {}", root.join(at).display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let relative = at.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if !skip.contains(&relative) {
                    walk(root, &relative, skip, found)?;
                }
            } else if kind.is_file() && relative.extension().is_some_and(|e| e == "o") {
                found.push(relative);
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(dir, Path::new(""), skip, &mut found)?;
    Ok(found)
}

/// The `crc_pin` rules a feature may compile into its objects, as (symbol, CRC): the
/// lines of the golden `abi/crc-pins.txt` of its vendor directory `source`, and the
/// `crc-pin` entries its vendor's `allow/` approves for its native exports and the
/// `c-data-export` items with a Rust source it approves for its pinned
/// `lunar::export_var!` entries (`pins`), which the export unit lunar generates carries
/// (the values that [`approve_pins`] and [`approve_vars`] hold against those entries).
fn allowed_crc_pins(source: &Path, pins: &FeaturePins) -> Result<BTreeSet<(String, String)>> {
    let golden = crate::kmi::crc_pins::read(source)?
        .unwrap_or_default()
        .into_iter()
        .map(|line| (line.pin.symbol, normalized_crc(&line.pin.crc)));
    let approved = pins
        .crc
        .iter()
        .map(|(symbol, crc)| (symbol.clone(), normalized_crc(crc)));
    let vars = pins
        .c_data
        .iter()
        .filter(|(_, data)| approves_var(data))
        .map(|(symbol, data)| (symbol.clone(), normalized_crc(&data.crc)));
    Ok(golden.chain(approved).chain(vars).collect())
}

/// Every `crc_pin` kABI rule in an object below `dir`, except those below the relative
/// directories `skip`, must be one of the `allowed` pairs ([`allowed_crc_pins`]), or, for
/// an object that `linked` names (relative to `dir`), one of the pairs it gives for that
/// object. Every object counts, whatever source or Kbuild rule produced it: hand-written
/// C, a `[[subdir]]` build that compiles `impl.c` into `variant.o`, generated glue, Rust
/// or assembler. The gate catches the pins that reach the objects without being in a
/// golden: through a macro, a header, or a Kbuild output of another name. It does not
/// look for objects that are expected and missing: a pin in a source that was not
/// compiled does not reach the kernel, and the static check already requires the pins of
/// the sources to equal the golden. Returns the number of objects read.
fn check_own_crc_pins(
    dir: &Path,
    allowed: &BTreeSet<(String, String)>,
    linked: &BTreeMap<PathBuf, BTreeSet<(String, String)>>,
    skip: &[PathBuf],
) -> Result<usize> {
    let mut read = 0;
    for relative in objects_below(dir, skip)? {
        let path = dir.join(&relative);
        let data = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let object = object::File::parse(data.as_slice())
            .with_context(|| format!("parse {}", path.display()))?;
        read += 1;
        let allowed = linked.get(&relative).unwrap_or(allowed);
        for (target, value) in object_crc_pins(&object)? {
            let crc = normalized_crc(&value);
            ensure!(
                allowed.contains(&(target.clone(), crc)),
                "{target}: {} pins its CRC to {value} with a crc_pin kABI rule that {} does not list, nor a crc-pin entry of the vendor's allow/ for a native export or a c-data-export item for a pinned export_var! entry; write the pin as ANDROID_KABI_CRC_PIN({target}, <crc>) directly in a C source of the feature, not through a macro, and run \"lunar vendor bless\"",
                relative.display(),
                crate::kmi::crc_pins::FILE,
            );
        }
    }
    Ok(read)
}

/// The CRC pin gate of the feature `feature_id` staged in `dir` (vendor directory
/// `source`, approved values `pins`) and of the features that contribute to it
/// ([`PinScope`]). The feature's own objects are every object below `dir` except those
/// below `contrib/<ID>/` of each contributor and below the nested feature directories;
/// each contributor's objects are those below its `contrib/<ID>/`, held against its own
/// golden (a contributing feature has no `[rust]`, so no native exports and no `crc-pin`
/// entries). A contributor whose directory is absent had nothing compiled (each of its
/// parts is off), so there is nothing to check. A feature that only contributes sources
/// to a host has no directory of its own: its objects are checked in the host's gate.
///
/// When the host builds a module, Kbuild links each object of several parts into
/// `<object>.o` (`ld -r`), which carries the kABI rules of every part, a contributor's
/// too. Each part was held against its owner's golden already, so such a linked object
/// ([`PinScope::linked`]) may hold the host's pins and those of the contributors to
/// that object.
fn check_crc_pins(
    dir: &Path,
    source: &Path,
    facts: &FeatureFacts,
    feature_id: &str,
    pins: &FeaturePins,
    scope: &PinScope,
) -> Result<usize> {
    if !dir.exists() {
        let spec = crate::build::manifest::read_build(source, facts)?;
        ensure!(
            spec.host().is_some() && spec.object.is_empty(),
            "feature {feature_id}: its staged directory {} is missing",
            dir.display()
        );
        return Ok(0);
    }
    let contributed: Vec<PathBuf> = scope
        .contributors
        .iter()
        .map(|(id, _)| PathBuf::from(crate::build::manifest::render::contrib_dir(id)))
        .collect();
    let skip: Vec<PathBuf> = contributed.iter().chain(&scope.nested).cloned().collect();
    let allowed =
        allowed_crc_pins(source, pins).with_context(|| format!("feature {feature_id}"))?;
    let golden_of = |id: &str| -> Result<BTreeSet<(String, String)>> {
        let (_, vendor) = scope
            .contributors
            .iter()
            .find(|(contributor, _)| contributor == id)
            .with_context(|| {
                format!("feature {id} links into {feature_id} but does not contribute to it")
            })?;
        allowed_crc_pins(vendor, &FeaturePins::default()).with_context(|| format!("feature {id}"))
    };
    let mut linked: BTreeMap<PathBuf, BTreeSet<(String, String)>> = BTreeMap::new();
    for (relative, ids) in &scope.linked {
        if dir.join(relative).is_file() {
            let mut union = allowed.clone();
            for id in ids {
                union.extend(golden_of(id)?);
            }
            linked.insert(relative.clone(), union);
        }
    }
    let mut read = check_own_crc_pins(dir, &allowed, &linked, &skip)
        .with_context(|| format!("feature {feature_id}"))?;
    for ((id, _), relative) in scope.contributors.iter().zip(&contributed) {
        let staged = dir.join(relative);
        if staged.is_dir() {
            read += check_own_crc_pins(&staged, &golden_of(id)?, &BTreeMap::new(), &[])
                .with_context(|| format!("feature {id}"))?;
        }
    }
    Ok(read)
}

fn check_c_data(object: &object::File<'_>, name: &str, size: u64) -> Result<()> {
    check_data_definition(object, name, size)?;
    let marker = format!("__export_symbol_{name}");
    ensure!(
        object
            .symbol_by_name(&marker)
            .is_some_and(|s| !s.is_undefined()),
        "{name}: missing C data export marker"
    );
    Ok(())
}

fn check_data_definition(object: &object::File<'_>, name: &str, size: u64) -> Result<()> {
    let symbol = object
        .symbol_by_name(name)
        .with_context(|| format!("missing C data {name}"))?;
    ensure!(
        !symbol.is_undefined()
            && symbol.is_global()
            && symbol.kind() == object::SymbolKind::Data
            && symbol.size() == size,
        "{name}: C data definition must have the approved size and ELF kind"
    );
    Ok(())
}

#[derive(Debug)]
struct CPrototype<'a> {
    name: &'a str,
    ret: &'a str,
    args: Vec<&'a str>,
}

/// A C type: identifiers separated by single spaces, then pointer stars
/// that may be qualified, as in `char *const`.
fn c_type_syntax(ty: &str) -> bool {
    let (base, pointers) = ty.split_at(ty.find('*').unwrap_or(ty.len()));
    let base = base.trim_end();
    !base.is_empty()
        && base.split(' ').all(ident)
        && pointers
            .split(['*', ' '])
            .all(|word| matches!(word, "" | "const" | "volatile"))
}

fn typed_name(declaration: &str) -> Result<(&str, &str)> {
    let declaration = declaration.trim();
    let split = declaration
        .rfind([' ', '*'])
        .context("C declaration requires a type and name")?
        + 1;
    let (ty, name) = declaration.split_at(split);
    let ty = ty.trim();
    ensure!(
        ident(name) && c_type_syntax(ty),
        "invalid C declaration {declaration:?}"
    );
    Ok((ty, name))
}

impl<'a> CPrototype<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let (head, params) = text
            .strip_suffix(')')
            .and_then(|text| text.split_once('('))
            .context("expected a named C function prototype")?;
        let (ret, name) = typed_name(head)?;
        let mut args = Vec::new();
        if params != "void" {
            for param in params.split(',') {
                let (_, arg) = typed_name(param.trim())?;
                ensure!(!args.contains(&arg), "duplicate C parameter {arg}");
                args.push(arg);
            }
        }
        Ok(Self { name, ret, args })
    }

    fn call_args(&self, params: &[&str], args: Option<&[GlueArg]>) -> Result<String> {
        let Some(args) = args else {
            return Ok(params.join(", "));
        };
        args.iter()
            .map(|arg| match arg {
                GlueArg::Parameter(name) if params.contains(&name.as_str()) => Ok(name.clone()),
                GlueArg::Integer(value) => Ok(value.to_string()),
                GlueArg::Parameter(name) => {
                    bail!("{}: unknown forwarded parameter {name}", self.name)
                }
            })
            .collect::<Result<Vec<_>>>()
            .map(|args| args.join(", "))
    }
}

#[derive(Default)]
struct GlueNames {
    bridges: BTreeMap<String, Option<String>>,
    functions: BTreeSet<String>,
    exports: BTreeMap<String, (bool, String)>,
    indirect: BTreeMap<String, Vec<String>>,
    native: BTreeSet<String>,
    storage: BTreeSet<String>,
}

fn export_kind(gpl: bool) -> &'static str {
    if gpl {
        "EXPORT_SYMBOL_GPL"
    } else {
        "EXPORT_SYMBOL"
    }
}

/// The names that the glue of the object `owner` defines, declares and
/// bridges, with each entry, helper and included feature header checked;
/// the plugin renders the unit itself.
fn glue_names(owner: &str, glue: &ObjectGlue) -> Result<GlueNames> {
    let all: Vec<&GlueEntry> = glue.glue_entries().collect();
    ensure!(
        !all.is_empty() || !glue.helpers.is_empty(),
        "{owner}: the object has glue = true, but its Rust sources define or name no glue; remove glue = true"
    );
    for header in glue.includes() {
        ensure!(
            header.ends_with(".h")
                && header
                    .split('/')
                    .all(|part| !part.is_empty() && !matches!(part, "." | ".."))
                && header
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte)),
            "the feature header {header:?} cannot be included: a header path holds only letters, digits and /._-"
        );
    }
    let mut names = GlueNames::default();
    let mut entries = BTreeSet::new();
    // The helpers are functions of the unit, which the kCFI gate covers.
    for helper in &glue.helpers {
        let name = helper.name.as_str();
        ensure!(
            ident(name) && entries.insert(name) && names.functions.insert(name.to_string()),
            "invalid or duplicate helper {name}"
        );
    }
    for &entry in &all {
        let (name, functions) = match entry {
            GlueEntry::Export {
                prototype,
                gpl,
                namespace,
            } => {
                let proto = CPrototype::parse(prototype)?;
                let paired = format!("lunar_rust_export_{}", proto.name);
                ensure!(
                    names.bridges.insert(paired.clone(), None).is_none(),
                    "duplicate Rust bridge {paired}"
                );
                names
                    .exports
                    .insert(proto.name.into(), (*gpl, namespace.clone()));
                (proto.name, vec![proto.name.to_string()])
            }
            GlueEntry::Hook { hook, prototype } => {
                let proto = CPrototype::parse(prototype)?;
                ensure!(
                    ident(hook)
                        && hook.starts_with("android_vh_")
                        && proto.ret == "void"
                        && !proto.args.is_empty(),
                    "invalid normal vendor hook declaration {hook}"
                );
                let bridge = format!("lunar_rust_vh_{}", proto.name);
                ensure!(
                    names
                        .bridges
                        .insert(bridge.clone(), Some(hook.clone()))
                        .is_none(),
                    "duplicate Rust bridge {bridge}"
                );
                (
                    proto.name,
                    vec![
                        format!("lunar_rust_vh_probe_{}", proto.name),
                        format!("{bridge}_register"),
                        format!("{bridge}_unregister"),
                    ],
                )
            }
            GlueEntry::Callback {
                prototype,
                target,
                args,
            } => {
                let proto = CPrototype::parse(prototype)?;
                ensure!(
                    ident(target) && target != proto.name,
                    "invalid callback target {target}"
                );
                proto.call_args(&proto.args, args.as_deref())?;
                (proto.name, vec![proto.name.to_string()])
            }
            GlueEntry::Native { prototype } => {
                // A prototype, or `<function typedef> <name>`.
                let name = if prototype.contains('(') {
                    CPrototype::parse(prototype)?.name
                } else {
                    native_name(prototype)?
                };
                names.native.insert(name.into());
                (name, Vec::new())
            }
            GlueEntry::Trace { event, prototype } => {
                let proto = CPrototype::parse(prototype)?;
                ensure!(
                    ident(event)
                        && proto.name == format!("rust_do_trace_{event}")
                        && proto.ret == "void"
                        && !proto.args.is_empty(),
                    "invalid C trace bridge for {event}"
                );
                (proto.name, vec![proto.name.to_string()])
            }
            GlueEntry::Indirect {
                prototype,
                args,
                targets,
            } => {
                let proto = CPrototype::parse(prototype)?;
                let (_, params) = proto
                    .args
                    .split_first()
                    .context("indirect call requires a callback parameter")?;
                proto.call_args(params, args.as_deref())?;
                ensure!(
                    targets.iter().all(|target| ident(target))
                        && targets.iter().collect::<BTreeSet<_>>().len() == targets.len(),
                    "{}: invalid or duplicate indirect targets",
                    proto.name
                );
                names
                    .indirect
                    .insert(proto.name.to_string(), targets.clone());
                (proto.name, vec![proto.name.to_string()])
            }
            GlueEntry::Declared { data, export } => {
                let name = &data.name;
                let mut array = data.c_type.split('[');
                let base = array.next().unwrap_or_default();
                ensure!(
                    ident(name)
                        && c_type_syntax(base.trim())
                        && array.all(|extent| extent.strip_suffix(']').is_some_and(array_extent)),
                    "{name}: invalid data type"
                );
                if let Some(gpl) = export {
                    names.exports.insert(name.clone(), (*gpl, String::new()));
                } else {
                    names.storage.insert(name.clone());
                }
                (name.as_str(), Vec::new())
            }
            GlueEntry::Srcu { name } => {
                ensure!(ident(name), "invalid SRCU domain {name:?}");
                names.storage.insert(name.clone());
                (name.as_str(), Vec::new())
            }
            GlueEntry::AtomicNotifierHead { name } => {
                ensure!(ident(name), "invalid atomic notifier head {name:?}");
                names.storage.insert(name.clone());
                (name.as_str(), Vec::new())
            }
            GlueEntry::PercpuSpinlock { name } => {
                ensure!(ident(name), "invalid per-CPU spinlock {name:?}");
                names.storage.insert(name.clone());
                (name.as_str(), Vec::new())
            }
            GlueEntry::PercpuRwlock { name } => {
                ensure!(ident(name), "invalid per-CPU rwlock {name:?}");
                names.storage.insert(name.clone());
                (name.as_str(), Vec::new())
            }
        };
        ensure!(entries.insert(name), "duplicate glue declaration {name}");
        for function in functions {
            ensure!(
                names.functions.insert(function.clone()),
                "duplicate glue function {function}"
            );
        }
    }
    for (_, namespace) in names.exports.values() {
        ensure!(
            namespace.is_empty() || ident(namespace),
            "invalid export namespace {namespace:?}"
        );
    }
    Ok(names)
}

/// Checks that `text` is a named C function prototype, as an export, hook,
/// callback, indirect call or trace bridge of object glue needs.
pub(crate) fn glue_prototype(text: &str) -> Result<()> {
    CPrototype::parse(text).map(drop)
}

/// Checks that `text` declares a native function of object glue: a named C
/// function prototype, or `<function typedef> <name>`.
pub(crate) fn native_declaration(text: &str) -> Result<()> {
    if text.contains('(') {
        return glue_prototype(text);
    }
    native_name(text).map(drop)
}

/// The name of a native declaration `<function typedef> <name>`.
fn native_name(text: &str) -> Result<&str> {
    let (ty, name) = text
        .trim()
        .rsplit_once(' ')
        .context("expected \"<function typedef> <name>\"")?;
    ensure!(
        ident(ty.trim()) && ident(name),
        "expected \"<function typedef> <name>\""
    );
    Ok(name)
}

/// The object glue bridges of the export facts `file`, by symbol, with the vendor hook of a
/// hook bridge.
fn bridges_in(file: &ExportFile) -> Result<BTreeMap<String, Option<String>>> {
    let mut declarations = BTreeMap::new();
    for bridge in &file.bridges {
        let bridge = parsed(bridge)?;
        declarations.insert(bridge.symbol.clone(), bridge.hook.clone());
    }
    Ok(declarations)
}

fn glue_sources(
    src: &DirFacts<'_>,
    dir: &Path,
    allowed_c: &BTreeSet<&Path>,
) -> Result<BTreeMap<String, Option<String>>> {
    let root = src.dir;
    let mut bridges = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        ensure!(
            !kind.is_symlink(),
            "object glue does not follow symlinks: {}",
            path.display()
        );
        if kind.is_dir() {
            for (name, hook) in glue_sources(src, &path, allowed_c)? {
                ensure!(
                    bridges.insert(name.clone(), hook).is_none(),
                    "duplicate Rust bridge {name}"
                );
            }
        } else {
            ensure!(
                path.extension().is_none_or(|ext| ext != "c")
                    || allowed_c.contains(path.strip_prefix(root)?),
                "object glue feature contains undeclared hand-written C: {}",
                path.display()
            );
            if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                let fact = src.path(&relative);
                if let Some(error) = src.facts.copy.text_error(&fact) {
                    bail!("{error}");
                }
                let file = src.exports_of(&fact)?;
                for (name, hook) in
                    bridges_in(file).with_context(|| format!("scan {}", path.display()))?
                {
                    ensure!(
                        bridges.insert(name.clone(), hook).is_none(),
                        "duplicate Rust bridge {name}"
                    );
                }
            }
        }
    }
    Ok(bridges)
}

/// The Rust leaf of the glue object `object`, its only Rust source, and
/// whether the object is mixed: a Rust object has no other source, a mixed
/// one only C sources beside it. Either has no parts and no branches.
fn glue_rust_leaf(object: &BuildObject) -> Result<(&str, bool)> {
    let leaf = object.rust_leaf().filter(|leaf| {
        stem(leaf) != Some(&object.name)
            && object
                .sources
                .iter()
                .all(|source| source == *leaf || source.ends_with(".c"))
    });
    ensure!(
        ident(&object.name)
            && object.part.is_empty()
            && object.branches.is_none()
            && leaf.is_some(),
        "{}: object glue requires a distinct Rust leaf and no conditional parts",
        object.name
    );
    Ok((leaf.expect("validated Rust leaf"), object.sources.len() > 1))
}

fn object_glue(src: &DirFacts<'_>, spec: &BuildSpec) -> Result<BTreeMap<String, GlueNames>> {
    let dir = src.dir;
    let mixed = spec
        .object
        .iter()
        .map(toml::Spanned::get_ref)
        .any(|object| object.glue && object.sources.len() > 1);
    ensure!(
        spec.subdir.is_empty() && (mixed || spec.flags.not_built.is_empty()),
        "object glue feature must own all its sources"
    );
    if let Some((file, _)) = header_sites(src)?.into_iter().next() {
        bail!(
            "{file}: object glue uses per-object headers, not {}",
            rust_runtime::item(src.facts.runtime_crate.as_deref(), "export_headers!")
        );
    }
    let mut result = BTreeMap::new();
    let mut bridges = BTreeMap::new();
    let mut symbols = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut allowed_c = BTreeSet::new();
    if mixed {
        let mut leaves = BTreeSet::new();
        for object in spec.object.iter().map(toml::Spanned::get_ref) {
            ensure!(
                object.part.is_empty() && object.branches.is_none(),
                "mixed object glue requires unconditional source lists"
            );
            for source in &object.sources {
                ensure!(
                    stem(source).is_some_and(|leaf| leaves.insert(leaf)),
                    "duplicate or invalid source leaf {source}"
                );
                if source.ends_with(".c") {
                    ensure!(
                        !spec.flags.generated.contains(source),
                        "mixed object glue requires existing C sources: {source}"
                    );
                    allowed_c.insert(Path::new(source));
                }
            }
        }
        for source in &spec.flags.not_built {
            ensure!(
                source.ends_with(".c") && stem(source).is_some_and(|leaf| leaves.insert(leaf)),
                "duplicate or invalid excluded C source {source}"
            );
            allowed_c.insert(Path::new(source));
        }
        for source in &allowed_c {
            ensure!(
                source
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    && dir.join(source).is_file(),
                "mixed object glue requires a feature-local C file: {}",
                source.display()
            );
        }
    }
    for object in spec.object.iter().map(toml::Spanned::get_ref) {
        ensure!(
            mixed || object.all_sources().all(|source| source.ends_with(".rs")),
            "object glue feature must use Rust sources before generation"
        );
        if !object.glue {
            continue;
        }
        let Some(glue) = &object.derived_glue else {
            bail!(
                "{}: object glue was not derived from the feature's sources",
                object.name
            );
        };
        let (leaf, _) = glue_rust_leaf(object)?;
        ensure!(
            roots.insert(leaf),
            "{}: duplicate Rust glue owner",
            object.name
        );
        let names = glue_names(&object.name, glue)
            .with_context(|| format!("{} object glue", object.name))?;
        for (name, hook) in &names.bridges {
            ensure!(
                bridges.insert(name.clone(), hook.clone()).is_none(),
                "duplicate glue bridge {name} across objects"
            );
        }
        for name in names
            .functions
            .iter()
            .chain(
                names
                    .exports
                    .keys()
                    .filter(|name| !names.functions.contains(*name)),
            )
            .chain(&names.native)
            .chain(&names.storage)
        {
            ensure!(
                symbols.insert(name.clone()),
                "duplicate glue symbol {name} across objects"
            );
        }
        ensure!(
            result.insert(object.name.clone(), names).is_none(),
            "duplicate object glue leaf {}",
            object.name
        );
    }
    if helper_request(spec)?.is_some() {
        ensure!(
            !dir.join(HELPER_BINDGEN_HEADER).exists()
                && !spec
                    .flags
                    .generated
                    .iter()
                    .any(|name| name == HELPER_BINDGEN_HEADER),
            "colliding generated bindgen input {HELPER_BINDGEN_HEADER}"
        );
    }
    let declared = glue_sources(src, dir, &allowed_c)?;
    for (name, hook) in &declared {
        ensure!(
            bridges.get(name) == Some(hook),
            "unowned Rust bridge or hook mismatch: {name}"
        );
    }
    for name in bridges.keys() {
        ensure!(
            declared.contains_key(name),
            "object glue has no Rust declaration for {name}"
        );
    }
    Ok(result)
}

fn check_glue_export_meta(
    names: &BTreeMap<String, (bool, String)>,
    baseline: &BTreeMap<String, crate::kmi::Export>,
) -> Result<()> {
    ensure!(
        names.keys().eq(baseline.keys()),
        "object glue export coverage differs from baseline"
    );
    for (name, (gpl, namespace)) in names {
        let expected = &baseline[name];
        ensure!(
            expected.kind == export_kind(*gpl) && expected.namespace == *namespace,
            "{name}: GPL/namespace mismatch against committed baseline"
        );
    }
    Ok(())
}

fn glue_exports(rendered: &BTreeMap<String, GlueNames>) -> BTreeMap<String, (bool, String)> {
    rendered
        .values()
        .flat_map(|glue| glue.exports.clone())
        .collect()
}

/// Returns the committed export baseline of a feature for one kernel source.
///
/// Export CRCs follow the kernel's types, so a feature that supports several kernel sources
/// commits `abi/expected-exports.<source>.symvers` for each source whose CRCs differ from the
/// default `abi/expected-exports.symvers`. Without a source, or without that file, the default
/// baseline applies.
fn read_expected(dir: &Path, source_id: Option<&str>) -> Result<String> {
    if let Some(id) = source_id {
        let path = dir.join(format!("abi/expected-exports.{id}.symvers"));
        if path.is_file() {
            return fs::read_to_string(&path).with_context(|| format!("read {}", path.display()));
        }
    }
    fs::read_to_string(dir.join(EXPECTED)).with_context(|| format!("read committed {EXPECTED}"))
}

/// The committed export baseline of a feature for one kernel source (see [`read_expected`]),
/// `None` when the feature commits none.
fn read_expected_if_any(dir: &Path, source_id: Option<&str>) -> Result<Option<String>> {
    let committed = source_id
        .map(|id| dir.join(format!("abi/expected-exports.{id}.symvers")))
        .into_iter()
        .chain([dir.join(EXPECTED)])
        .any(|path| path.is_file());
    committed.then(|| read_expected(dir, source_id)).transpose()
}

/// Fails when the committed baseline of the kernel source lists an export that the final
/// exports `final_exports` lack: a row left after its export is gone is a stale ABI promise,
/// whatever made the export (native, glue, declared C data or C code). A baseline of
/// comments only lists nothing. A built-in feature exports from vmlinux; a module feature
/// exports from its module, and a row whose owner is vmlinux belongs to the kernel image,
/// which the module's exports do not cover.
fn check_baseline_exported(
    source: &Path,
    source_id: Option<&str>,
    mode: FeatureMode,
    final_exports: impl FnOnce() -> Result<String>,
) -> Result<()> {
    let Some(text) = read_expected_if_any(source, source_id)? else {
        return Ok(());
    };
    if text
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Ok(());
    }
    let listed = expected_exports(&text)?;
    let actual = crate::kmi::parse_symvers(&final_exports()?);
    let missing: Vec<&str> = listed
        .iter()
        .filter(|(name, row)| match mode {
            FeatureMode::Builtin => actual.get(*name).is_none_or(|e| e.module != "vmlinux"),
            FeatureMode::Module => row.module != "vmlinux" && !actual.contains_key(*name),
        })
        .map(|(name, _)| name.as_str())
        .collect();
    ensure!(
        missing.is_empty(),
        "the committed export baseline lists {}, which {} does not export: remove {} from abi/expected-exports*.symvers or restore the export",
        missing.join(", "),
        match mode {
            FeatureMode::Builtin => "vmlinux",
            FeatureMode::Module => "the build",
        },
        if missing.len() == 1 { "it" } else { "them" }
    );
    Ok(())
}

fn glue_export_baseline(
    dir: &Path,
    exports: &BTreeMap<String, (bool, String)>,
    source_id: Option<&str>,
) -> Result<BTreeMap<String, crate::kmi::Export>> {
    if exports.is_empty() {
        return Ok(BTreeMap::new());
    }
    let baseline = expected_exports(
        &read_expected(dir, source_id)
            .context("object glue exports require a committed baseline")?,
    )?;
    check_glue_export_meta(exports, &baseline)?;
    Ok(baseline)
}

/// The glue part of [`check_exports`] for the feature in the vendor directory `source`:
/// the export markers and the final exports of each glue object, then the failure of the
/// plugin's checks of the glue objects, then the kCFI readings of the generated functions
/// against `abi/expected-glue.kcfi`. `read` holds what the plugin read.
fn check_object_glue(
    source: &Path,
    facts: &FeatureFacts,
    symvers: &Path,
    spec: &BuildSpec,
    source_id: Option<&str>,
    read: &Read<'_>,
) -> Result<usize> {
    let src = DirFacts {
        dir: source,
        facts,
        renames: &[],
        patches: true,
    };
    let rendered = object_glue(&src, spec)?;
    let exports = glue_exports(&rendered);
    let baseline = glue_export_baseline(source, &exports, source_id)?;
    let actual = crate::kmi::parse_symvers(&fs::read_to_string(symvers)?);
    let mut kcfi = super::generated_glue::GeneratedGlue::new(source)?;
    let owners: Vec<&BuildObject> = spec
        .object
        .iter()
        .map(toml::Spanned::get_ref)
        .filter(|owner| owner.glue)
        .collect();
    for owner in &owners {
        let names = &rendered[&owner.name];
        let found = read.markers_of(&owner.name, Generated::Glue)?;
        ensure!(
            found == names.exports.keys().map(String::as_str).collect(),
            "{}: compiled export marker coverage differs",
            owner.name
        );
        for name in names.exports.keys() {
            let found = actual
                .get(name)
                .with_context(|| format!("missing authoritative export {name}"))?;
            let expected = &baseline[name];
            ensure!(
                found.crc == expected.crc
                    && found.kind == expected.kind
                    && found.namespace == expected.namespace,
                "{name}: final CRC/GPL/namespace differs from baseline: expected {expected:?}, found {found:?}"
            );
            ensure!(
                found.module == "vmlinux"
                    || Path::new(&found.module)
                        .file_name()
                        .is_some_and(|leaf| leaf == owner.name.as_str()),
                "{name}: authoritative export owner differs from {}",
                owner.name
            );
        }
    }
    // The plugin's checks of the glue objects come after the export markers and the
    // final exports, as they did when lunar read the objects itself.
    read.failed()?;
    let glue = read.glue()?;
    for owner in &owners {
        let names = &rendered[&owner.name];
        // A glue object that the plugin did not read has no readings.
        let none = GlueOwner {
            owner: owner.name.clone(),
            ..GlueOwner::default()
        };
        let found = glue
            .owners
            .iter()
            .find(|found| found.owner == owner.name)
            .unwrap_or(&none);
        kcfi.check(
            &owner.name,
            found,
            &names.functions,
            &names.indirect,
            &names.native,
        )?;
    }
    kcfi.finish()?;
    Ok(baseline.len())
}

/// What staging asks the provider's plugin to render for the native exports or the object
/// glue of one staged feature, judged.
#[derive(Debug, Default)]
pub struct ExportRequests {
    pub native: Vec<NativeRequest>,
    pub glue: Vec<GlueRequest>,
    pub helper_header: Option<HelperHeader>,
}

/// Judges the native exports or the object glue of the feature staged in `dir` before
/// anything is generated, and returns what the plugin is to render. No vendor source is
/// modified. `source` is its vendor directory, whose `abi/` holds the committed baselines
/// (they are not staged); `pins` are the KMI values the feature's vendor approves for it.
/// The source facts of `v2` name its files as the vendor tree does; `renames` holds the
/// vendor name and the staged name of each Rust root that staging renamed.
pub fn judge(
    dir: &Path,
    source: &Path,
    v2: &V2Feature,
    pins: &FeaturePins,
    renames: &[(String, String)],
) -> Result<ExportRequests> {
    let src = DirFacts {
        dir,
        facts: &v2.facts,
        renames,
        patches: false,
    };
    if v2.build.has_object_glue() {
        no_glue_pins(&v2.id, pins)?;
        no_glue_vars(&src, v2.facts.runtime_crate.as_deref())?;
        return judge_object_glue(&src, source, &v2.build);
    }
    judge_native(&src, source, &v2.id, &v2.build, pins).map(|native| ExportRequests {
        native,
        ..ExportRequests::default()
    })
}

/// The glue of each glue object of the feature `spec` staged in `src`, checked against
/// the committed baseline in `source`, and the bindgen input of its helpers.
fn judge_object_glue(
    src: &DirFacts<'_>,
    source: &Path,
    spec: &BuildSpec,
) -> Result<ExportRequests> {
    let rendered = object_glue(src, spec)?;
    let exports = glue_exports(&rendered);
    // The committed baseline is the export list: it must name exactly the glue exports.
    glue_export_baseline(source, &exports, None)?;
    let glue = spec
        .object
        .iter()
        .map(toml::Spanned::get_ref)
        .filter(|object| object.glue)
        .map(|object| GlueRequest {
            object: object.name.clone(),
            glue: object
                .derived_glue
                .clone()
                .expect("object_glue checked that the glue is derived"),
        })
        .collect();
    Ok(ExportRequests {
        native: Vec::new(),
        glue,
        helper_header: helper_request(spec)?,
    })
}

/// The bindgen input of a feature whose glue defines helpers ([`HELPER_BINDGEN_HEADER`]):
/// the `[rust.bindgen]` header and every helper; `None` without helpers.
fn helper_request(spec: &BuildSpec) -> Result<Option<HelperHeader>> {
    let helpers: Vec<Helper> = spec.glue_helpers().cloned().collect();
    if helpers.is_empty() {
        return Ok(None);
    }
    let bindgen = spec
        .rust
        .as_ref()
        .and_then(|rust| rust.bindgen.as_ref())
        .context("LUNAR_RUST_HELPER functions reach Rust through bindgen, and the feature has no [rust] bindgen")?;
    Ok(Some(HelperHeader {
        bindgen_header: bindgen.header.clone(),
        helpers,
    }))
}

/// Judges the native exports and the `lunar::export_var!` entries of the feature `id`
/// staged in `src`: each declaration approved, derived and held against the committed
/// baseline read from the vendor directory `source`. Returns one request per exporting
/// object, in object order, each with its exports in name order and its variables in
/// symbol order.
fn judge_native(
    src: &DirFacts<'_>,
    source: &Path,
    id: &str,
    build: &BuildSpec,
    pins: &FeaturePins,
) -> Result<Vec<NativeRequest>> {
    let krate = src.facts.runtime_crate.as_deref();
    let files = scan_files(src)?;
    let declared = all_declared(&files);
    let var_files = scan_vars(src, &files)?;
    let vars = all_vars(&var_files);
    // Before the early return: an entry for a feature without native exports is an error.
    approve_vars(&var_files, &|file| src.path(file), pins)
        .with_context(|| format!("feature {id}"))?;
    approve_pins(&declared_pins(&declared), pins).with_context(|| format!("feature {id}"))?;
    let header_sites = header_sites(src)?;
    if declared.is_empty() {
        if let Some((file, _)) = header_sites.iter().next() {
            bail!(
                "{file}: {} without a native export in the feature",
                rust_runtime::item(krate, "export_headers!")
            );
        }
        if vars.is_empty() {
            return Ok(Vec::new());
        }
    }
    let owners = export_owners(build, &files, krate)?;
    let var_owners = var_owners(build, &var_files, src.facts, src.renames)?;
    let exports = derive_exports(&declared, &owners, src.facts, &|root| src.path(root))?;
    // The committed consumer ABI is independent of source declarations and object records.
    let baseline = expected_exports(
        &fs::read_to_string(source.join(EXPECTED))
            .with_context(|| format!("native exports require committed {EXPECTED}"))?,
    )?;
    let data = c_data(src, build, pins, true)?;
    no_data_vars(&data, &vars)?;
    check_declarations(
        &exports,
        &without_vars(&vars, native_baseline(id, &data, &baseline)?)?,
        pins,
    )?;
    let headers = root_headers(header_sites, &owners, krate)?;
    let mut by_object: BTreeMap<usize, NativeRequest> = BTreeMap::new();
    let request = |object: usize, root: &str| NativeRequest {
        object: build.object[object].get_ref().name.clone(),
        root: root.to_string(),
        headers: headers.get(root).cloned().unwrap_or_default(),
        exports: Vec::new(),
        vars: Vec::new(),
    };
    for (name, export) in &exports {
        let (object, root) = owners[name];
        by_object
            .entry(object)
            .or_insert_with(|| request(object, root))
            .exports
            .push(NativeExport {
                export: export.clone(),
                args: declared[name].args.clone(),
            });
    }
    for (name, var) in &vars {
        let (object, root) = var_owners[name];
        by_object
            .entry(object)
            .or_insert_with(|| request(object, root))
            .vars
            .push(var.clone());
    }
    Ok(by_object.into_values().collect())
}

/// A `lunar::export_var!` entry defines its C storage in the generated unit; a C data
/// export of `data` ([`c_data`]) of the same name would define it twice.
fn no_data_vars(data: &[CData], vars: &BTreeMap<String, ExportVar>) -> Result<()> {
    if let Some(item) = data.iter().find(|item| vars.contains_key(&item.name)) {
        bail!(
            "{}: both an export_var! entry and a C data export of {} define it",
            item.name,
            item.source
        );
    }
    Ok(())
}

/// Object glue defines the C data it exports itself; a `lunar::export_var!` entry in a
/// feature with object glue would get no storage.
fn no_glue_vars(src: &DirFacts<'_>, krate: Option<&str>) -> Result<()> {
    let vars = scan_vars(src, &BTreeMap::new())?;
    if let Some((file, _)) = vars.iter().next() {
        bail!(
            "{file}: {} in a feature with object glue; declare the data in the glue",
            rust_runtime::item(krate, "export_var!")
        );
    }
    Ok(())
}

/// Object glue declares its exports and their ABI per object; the pins of native exports
/// do not apply to it, so an entry for such a feature is an error rather than unused.
fn no_glue_pins(id: &str, pins: &FeaturePins) -> Result<()> {
    ensure!(
        pins.crc.is_empty() && pins.c_data.is_empty(),
        "{id}: a feature with object glue takes no crc-pin or c-data-export entry in its vendor's allow/"
    );
    Ok(())
}

/// What the provider's plugin read of the objects of one built unit for the export gate,
/// with its gate `export-records`: the export records of the Rust roots, the export
/// markers of the generated C units and the kCFI readings of the glue.
#[derive(Debug, Clone, Copy)]
pub struct ExportFacts<'a> {
    /// The reconciled facts of the unit.
    pub facts: &'a InspectFacts,
    /// Why the gate failed; `None` when it passed.
    pub failure: Option<&'a Failure>,
}

/// The export facts of the feature `id` as its judgments read them: the plugin's, or
/// complete and empty ones for a feature that was not handed to the plugin.
struct Read<'a> {
    id: &'a str,
    facts: Option<ExportFacts<'a>>,
}

static NO_RECORDS: ExportRecords = ExportRecords {
    objects: Vec::new(),
    records: Vec::new(),
};
static NO_MARKERS: ExportMarkers = ExportMarkers {
    objects: Vec::new(),
};
static NO_GLUE: GlueKcfi = GlueKcfi { owners: Vec::new() };

impl<'a> Read<'a> {
    /// The error at the feature of the failure of the plugin's gate.
    fn failed(&self) -> Result<()> {
        match self.facts.and_then(|facts| facts.failure) {
            Some(failure) => Err(crate::build::inspect::chain_error(failure)
                .coded(ErrorDetails::default().at(self.id))),
            None => Ok(()),
        }
    }

    /// The value of the fact `kind` that `of` picks; `empty` without facts.
    fn value<T>(
        &self,
        of: impl Fn(&'a InspectFacts) -> &'a Option<Fact<T>>,
        kind: &str,
        empty: &'a T,
    ) -> Result<&'a T> {
        match self.facts {
            None => Ok(empty),
            Some(facts) => crate::build::inspect::fact(of(facts.facts), kind)
                .map_err(|err| err.coded(ErrorDetails::default().at(self.id))),
        }
    }

    fn records(&self) -> Result<&'a ExportRecords> {
        self.value(|f| &f.export_records, "export_records", &NO_RECORDS)
    }

    fn glue(&self) -> Result<&'a GlueKcfi> {
        self.value(|f| &f.glue_kcfi, "glue_kcfi", &NO_GLUE)
    }

    /// The object of the generated native unit of the object `object` that defines the
    /// export marker of `name`, relative to the unit's directory.
    fn native_unit(&self, object: &str, name: &str) -> Result<&'a str> {
        let markers = self.value(|f| &f.export_markers, "export_markers", &NO_MARKERS)?;
        markers
            .objects
            .iter()
            .find(|found| {
                found.object == object
                    && found.kind == Generated::Native
                    && found.names.iter().any(|found| found == name)
            })
            .map(|found| found.file.as_str())
            .with_context(|| {
                format!("{name}: no generated native unit of object {object} exports it")
            })
    }

    /// The names of the export markers that the generated C unit of `kind` of the object
    /// `object` defines; none when the plugin reports no such unit.
    fn markers_of(&self, object: &str, kind: Generated) -> Result<BTreeSet<&'a str>> {
        let markers = self.value(|f| &f.export_markers, "export_markers", &NO_MARKERS)?;
        Ok(markers
            .objects
            .iter()
            .filter(|found| found.object == object && found.kind == kind)
            .flat_map(|found| found.names.iter().map(String::as_str))
            .collect())
    }
}

/// The fields of a native export that its object record holds.
#[derive(Debug, PartialEq)]
struct Recorded<'a> {
    gpl: bool,
    namespace: &'a str,
    pin: &'a str,
    signature: &'a ExportSignature,
}

/// The object of the Rust root `root`, relative to the unit's directory: what holds its
/// export records.
pub(crate) fn root_object(root: &str) -> String {
    Path::new(root)
        .with_extension("o")
        .to_string_lossy()
        .into_owned()
}

/// The source facts `facts` of a feature, which name its files as its vendor directory
/// `source` does.
fn vendor_facts<'a>(source: &'a Path, facts: &'a FeatureFacts) -> DirFacts<'a> {
    DirFacts {
        dir: source,
        facts,
        renames: &[],
        patches: true,
    }
}

/// [`scan_files`] and [`scan_vars`] of `src`, each file by its staged name: `renames`
/// holds the vendor name and the staged name of each renamed Rust root.
#[expect(
    clippy::type_complexity,
    reason = "the declarations of each file, then the variables of each file"
)]
fn staged_files(
    src: &DirFacts<'_>,
    renames: &[(String, String)],
) -> Result<(
    BTreeMap<String, BTreeMap<String, Declared>>,
    BTreeMap<String, BTreeMap<String, ExportVar>>,
)> {
    fn staged<T>(files: BTreeMap<String, T>, renames: &[(String, String)]) -> BTreeMap<String, T> {
        files
            .into_iter()
            .map(|(file, items)| {
                let staged = renames
                    .iter()
                    .find(|(from, _)| *from == file)
                    .map_or(file, |(_, to)| to.clone());
                (staged, items)
            })
            .collect()
    }
    let files = scan_files(src)?;
    let vars = scan_vars(src, &files)?;
    Ok((staged(files, renames), staged(vars, renames)))
}

/// The objects of `spec` that own a native export or a `lunar::export_var!` entry of the
/// feature in the vendor directory `source` with the source facts `facts`, by name
/// ([`export_owners`], [`var_owners`]): those whose generated C unit defines export
/// markers. None in a feature with object glue. `spec` names its Rust roots by their
/// staged names, `renames` the renamed ones.
pub(crate) fn exporting_objects(
    source: &Path,
    facts: &FeatureFacts,
    spec: &BuildSpec,
    renames: &[(String, String)],
) -> Result<BTreeSet<String>> {
    if spec.has_object_glue() {
        return Ok(BTreeSet::new());
    }
    let krate = facts.runtime_crate.as_deref();
    let (files, vars) = staged_files(&vendor_facts(source, facts), renames)?;
    let functions = export_owners(spec, &files, krate)?;
    let vars = var_owners(spec, &vars, facts, renames)?;
    Ok(functions
        .into_values()
        .chain(vars.into_values())
        .map(|(object, _)| spec.object[object].get_ref().name.clone())
        .collect())
}

/// The run-time parameters with a prefix and without a `#[cfg]` that the Rust sources of
/// each glue object of `spec` declare, in source order, by object: those whose
/// descriptors the provider's plugin checks. None in a feature without object glue.
/// `source`, `facts`, `spec` and `renames` are as for [`exporting_objects`].
pub(crate) fn glue_params(
    source: &Path,
    facts: &FeatureFacts,
    spec: &BuildSpec,
    renames: &[(String, String)],
) -> Result<BTreeMap<String, Vec<RustParam>>> {
    if !spec.has_object_glue() {
        return Ok(BTreeMap::new());
    }
    let mut paths: Vec<String> = vendor_facts(source, facts)
        .rust_paths()?
        .into_iter()
        .map(|(file, _)| {
            renames
                .iter()
                .find(|(from, _)| *from == file)
                .map_or(file, |(_, to)| to.clone())
        })
        .collect();
    paths.sort();
    let parameters = crate::build::manifest::params::source_declarations(
        &paths,
        Some(spec),
        &facts.renamed(renames),
        |_| None,
    )?;
    let mut result: BTreeMap<String, Vec<RustParam>> = BTreeMap::new();
    for (_, object, param) in &parameters {
        let Some(object) = object else {
            continue;
        };
        if param.prefix.is_some() && !param.conditional {
            result
                .entry(object.clone())
                .or_default()
                .push(param.to_rust()?);
        }
    }
    Ok(result)
}

/// Compare the export records of the Rust roots and the export markers of the generated
/// C units, as the provider's plugin read them (`inspected`, [`ExportFacts`]; `None` for
/// a feature that was not handed to it, which then has none), with the declarations one
/// to one, after the CRC pin gate of the feature and its contributors (`scope`, see
/// [`check_crc_pins`]). `pins` are the KMI values the feature's vendor approves for it.
#[expect(
    clippy::too_many_arguments,
    reason = "the gate needs the staged and vendor directories, the exports, the feature, its mode, branch, approved values, the features planned with it and what the plugin read"
)]
pub fn check(
    dir: &Path,
    source: &Path,
    facts: &FeatureFacts,
    symvers: &Path,
    feature_id: &str,
    mode: FeatureMode,
    source_id: Option<&str>,
    pins: &FeaturePins,
    scope: &PinScope,
    inspected: Option<ExportFacts<'_>>,
) -> Result<Passed> {
    ensure!(
        crate::config::is_feature_id(feature_id),
        "expected a normalized full feature ID, got {feature_id:?}"
    );
    let pin_objects = check_crc_pins(dir, source, facts, feature_id, pins, scope)?;
    let read = Read {
        id: feature_id,
        facts: inspected,
    };
    let exports = check_exports(
        dir, source, facts, symvers, feature_id, mode, source_id, pins, &read,
    )?;
    Ok(Passed {
        exports,
        pin_objects,
    })
}

/// The export part of [`check`].
#[expect(
    clippy::too_many_arguments,
    reason = "the export part takes what the gate takes, but the features planned with it"
)]
fn check_exports(
    dir: &Path,
    source: &Path,
    facts: &FeatureFacts,
    symvers: &Path,
    feature_id: &str,
    mode: FeatureMode,
    source_id: Option<&str>,
    pins: &FeaturePins,
    read: &Read<'_>,
) -> Result<usize> {
    let mut spec = crate::build::manifest::read_build(source, facts)?;
    // The object files of Rust roots carry their staged names, and so do the
    // declaring files read from the vendor tree.
    let renames = spec.stage_rust_roots();
    // The baseline is the feature's export list: every row must still be exported.
    check_baseline_exported(source, source_id, mode, || {
        fs::read_to_string(symvers)
            .with_context(|| format!("missing authoritative exports {}", symvers.display()))
    })?;
    let src = vendor_facts(source, facts);
    if spec.has_object_glue() {
        no_glue_pins(feature_id, pins)?;
        return check_object_glue(source, facts, symvers, &spec, source_id, read);
    }
    let (files, var_files) = staged_files(&src, &renames)?;
    let declared = all_declared(&files);
    let vars = all_vars(&var_files);
    // Name roots as the vendor tree does, not by their staged names.
    let shown = |root: &str| {
        renames
            .iter()
            .find(|(_, to)| to == root)
            .map_or(root, |(from, _)| from.as_str())
            .to_owned()
    };
    approve_vars(&var_files, &shown, pins).with_context(|| format!("feature {feature_id}"))?;
    approve_pins(&declared_pins(&declared), pins)
        .with_context(|| format!("feature {feature_id}"))?;
    let owners = export_owners(&spec, &files, facts.runtime_crate.as_deref())?;
    let var_owners = var_owners(&spec, &var_files, facts, &renames)?;
    let expected = derive_exports(&declared, &owners, facts, &shown)?;
    // What the plugin read is there to judge only when its gate passed.
    read.failed()?;
    // Only leaf Rust objects: composite .o and .ko repeat their members' inventories.
    let roots: BTreeMap<String, &str> = rust_roots(&spec)
        .into_iter()
        .map(|(_, root)| (root_object(root), root))
        .collect();
    let mut found = BTreeMap::new();
    let mut found_in = BTreeMap::new();
    for record in &read.records()?.records {
        let name = record.name.as_str();
        let root = *roots.get(&record.object).with_context(|| {
            format!(
                "lunar bug: export record {name} of feature {feature_id} is in {}, which holds no Rust root",
                record.object
            )
        })?;
        if let Some(before) = found_in.insert(name, root) {
            ensure!(before != root, "duplicate or renamed export record");
            bail!("duplicate export records across roots");
        }
        found.insert(
            name,
            Recorded {
                gpl: record.gpl,
                namespace: &record.namespace,
                pin: &record.pin,
                signature: &record.signature,
            },
        );
    }
    let declared_records: BTreeMap<&str, Recorded> = expected
        .iter()
        .map(|(name, e)| {
            (
                name.as_str(),
                Recorded {
                    gpl: e.gpl,
                    namespace: &e.namespace,
                    pin: &e.pin,
                    signature: &e.signature,
                },
            )
        })
        .collect();
    ensure!(
        declared_records == found,
        "native export source/object records differ: expected {declared_records:?}, found {found:?}"
    );
    let data = c_data(&src, &spec, pins, !expected.is_empty() || !vars.is_empty())?;
    no_data_vars(&data, &vars)?;
    if expected.is_empty() && data.is_empty() && vars.is_empty() {
        return Ok(0);
    }
    let mut markers: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
    for (name, (object, root)) in &owners {
        let held = found_in[name.as_str()];
        ensure!(
            held == *root,
            "{name}: export record is in {}, not in the Rust root {} that declares it",
            shown(held),
            shown(root)
        );
        markers.entry(*object).or_default().insert(name.as_str());
    }
    for (name, (object, _)) in &var_owners {
        markers.entry(*object).or_default().insert(name.as_str());
    }
    for (object, names) in markers {
        let found = read.markers_of(&spec.object[object].get_ref().name, Generated::Native)?;
        ensure!(found == names, "native export marker coverage differs");
    }
    // modpost's authoritative CRC/GPL/namespace view, for modules and builtins alike.
    let baseline = expected_exports(
        &read_expected(source, source_id).context("native exports require a committed baseline")?,
    )?;
    let final_exports = fs::read_to_string(symvers)
        .with_context(|| format!("missing authoritative exports {}", symvers.display()))?;
    check_symvers(
        &expected,
        &without_vars(&vars, native_baseline(feature_id, &data, &baseline)?)?,
        &final_exports,
        pins,
    )?;
    for (name, (object, _)) in &owners {
        check_provider(
            &final_exports,
            name,
            &spec.object[*object].get_ref().name,
            mode,
        )?;
    }
    let actual = crate::kmi::parse_symvers(&final_exports);
    let mut count = expected.len();
    for item in &data {
        let CData {
            name,
            source: leaf,
            size,
            ..
        } = item;
        let owner = spec
            .object
            .iter()
            .map(toml::Spanned::get_ref)
            .find(|object| object.all_sources().any(|s| s == leaf))
            .with_context(|| format!("{name}: approved C data source is absent from the build"))?;
        declared_c_data_unpinned(source, item)?;
        let data = fs::read(dir.join(leaf).with_extension("o"))?;
        let compiled = object::File::parse(data.as_slice())?;
        check_c_data(&compiled, name, *size)?;
        // Whatever spelling the sources use (a header, a macro, the rule itself), the
        // compiled object carries the rule gendwarfksyms applies.
        ensure!(
            item.stock_crc.is_some()
                || !object_crc_pins(&compiled)?
                    .iter()
                    .any(|(target, _)| target == name),
            "{name}: {} pins its CRC with a crc_pin kABI rule; a C data export with a stock CRC needs a c-data-export entry for the feature in its vendor's allow/, not LUNAR_RUST_EXPORT_VAR",
            std::path::Path::new(leaf).with_extension("o").display()
        );
        let found = actual
            .get(name)
            .with_context(|| format!("missing authoritative C export {name}"))?;
        let committed = &baseline[name];
        ensure!(
            found.crc == committed.crc
                && found.kind == committed.kind
                && found.namespace == committed.namespace,
            "{name}: final C data CRC/GPL/namespace mismatch"
        );
        check_provider(&final_exports, name, &owner.name, mode)?;
        count += 1;
    }
    for (name, (object, _)) in &var_owners {
        let var = &vars[name];
        let owner = &spec.object[*object].get_ref().name;
        let unit = read.native_unit(owner, name)?;
        let data = fs::read(dir.join(unit)).with_context(|| format!("read {unit}"))?;
        let compiled = object::File::parse(data.as_slice())?;
        check_c_data(&compiled, name, var_size(&var.c))?;
        // The generated unit carries the pin that export_var! declares, and no other.
        let rules: Vec<String> = object_crc_pins(&compiled)?
            .into_iter()
            .filter(|(target, _)| target == name)
            .map(|(_, value)| normalized_crc(&value))
            .collect();
        let pinned: Vec<String> = (!var.pin.is_empty())
            .then(|| normalized_crc(&var.pin))
            .into_iter()
            .collect();
        ensure!(
            rules == pinned,
            "{name}: {unit} has the crc_pin kABI rules {rules:?}, but export_var! declares {pinned:?}"
        );
        let found = actual
            .get(name)
            .with_context(|| format!("missing authoritative C export {name}"))?;
        let committed = &baseline[name];
        ensure!(
            found.crc == committed.crc
                && found.kind == committed.kind
                && found.namespace == committed.namespace,
            "{name}: final C data CRC/GPL/namespace mismatch"
        );
        ensure!(
            var.pin.is_empty() || found.crc == var.pin,
            "{name}: final CRC does not match approved crc_pin"
        );
        check_provider(&final_exports, name, owner, mode)?;
        count += 1;
    }
    Ok(count)
}

/// Checks that the final exports `symvers` hold one record of `name` and that it comes from
/// the object `owner` that exports it: from `vmlinux` in a built-in feature, from the module
/// `owner` otherwise.
fn check_provider(symvers: &str, name: &str, owner: &str, mode: FeatureMode) -> Result<()> {
    let providers = symvers
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').skip(1);
            let (symbol, module) = (fields.next()?, fields.next()?);
            (symbol == name).then_some(module)
        })
        .collect::<Vec<_>>();
    let [provider] = providers[..] else {
        bail!("{name}: the final exports must hold one record of it, found {providers:?}");
    };
    let owned = match mode {
        FeatureMode::Builtin => provider == "vmlinux",
        // modpost names a module by its path, relative or absolute depending on the kernel.
        FeatureMode::Module => Path::new(provider)
            .file_name()
            .is_some_and(|leaf| leaf == owner),
    };
    ensure!(
        owned,
        "{name}: final export provider {provider} is not {}",
        match mode {
            FeatureMode::Builtin => "vmlinux",
            FeatureMode::Module => owner,
        }
    );
    Ok(())
}

pub(crate) fn expected_exports(text: &str) -> Result<BTreeMap<String, crate::kmi::Export>> {
    let mut exports = BTreeMap::new();
    for line in text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
    {
        // Five fields with `-` as the module, or an audited Module.symvers excerpt whose
        // module field names the owner and whose namespace field is omitted.
        let fields = line.split('\t').collect::<Vec<_>>();
        ensure!(
            matches!(fields.len(), 4 | 5),
            "expected export list requires four or five tab-separated fields"
        );
        ensure!(
            ident(fields[1]) && (fields[2] == "-" || ident(fields[2])),
            "invalid expected export identity"
        );
        ensure!(
            fields[0].len() == 10
                && fields[0].starts_with("0x")
                && u32::from_str_radix(&fields[0][2..], 16).is_ok(),
            "invalid expected CRC"
        );
        ensure!(
            matches!(fields[3], "EXPORT_SYMBOL" | "EXPORT_SYMBOL_GPL")
                && fields.get(4).is_none_or(|ns| ns.is_empty() || ident(ns)),
            "invalid expected export attributes"
        );
        let parsed = crate::kmi::parse_symvers(line)
            .remove(fields[1])
            .context("invalid expected export")?;
        ensure!(
            exports.insert(fields[1].into(), parsed).is_none(),
            "duplicate expected export"
        );
    }
    ensure!(!exports.is_empty(), "empty expected export list");
    Ok(exports)
}

fn check_declarations(
    expected: &BTreeMap<String, Export>,
    baseline: &BTreeMap<String, crate::kmi::Export>,
    pins: &FeaturePins,
) -> Result<()> {
    ensure!(
        expected.keys().eq(baseline.keys()),
        "native export list coverage differs from committed baseline"
    );
    for (name, e) in expected {
        let b = &baseline[name];
        ensure!(
            b.kind
                == if e.gpl {
                    "EXPORT_SYMBOL_GPL"
                } else {
                    "EXPORT_SYMBOL"
                }
                && b.namespace == e.namespace,
            "{name}: GPL/namespace mismatch against committed baseline"
        );
        if let Some(crc) = pins.crc.get(name) {
            ensure!(
                e.pin == *crc && b.crc == *crc,
                "{name}: approved crc_pin differs from committed baseline"
            );
        }
    }
    Ok(())
}

fn check_symvers(
    expected: &BTreeMap<String, Export>,
    baseline: &BTreeMap<String, crate::kmi::Export>,
    symvers: &str,
    pins: &FeaturePins,
) -> Result<()> {
    check_declarations(expected, baseline, pins)?;
    let actual = crate::kmi::parse_symvers(symvers);
    for (name, b) in baseline {
        let a = actual
            .get(name)
            .with_context(|| format!("missing generated export {name}"))?;
        ensure!(
            a.crc == b.crc,
            "{name}: export CRC mismatch: expected {}, actual {}",
            b.crc,
            a.crc
        );
        ensure!(
            a.kind == b.kind && a.namespace == b.namespace,
            "{name}: GPL/namespace mismatch"
        );
        if let Some(crc) = pins.crc.get(name) {
            ensure!(
                a.crc == *crc,
                "{name}: final CRC does not match approved crc_pin"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::manifest::objects::{DataDeclarationExt, DerivedEntryExt};
    use lunar_plugin_api::inspect::{ExportRecord, ObjectMarkers};

    /// [`native_baseline`] of a feature without native exports' own C data: only the
    /// C data exports that `pins` approve leave the baseline.
    fn approved_baseline(
        feature: &str,
        baseline: &BTreeMap<String, crate::kmi::Export>,
        pins: &FeaturePins,
    ) -> Result<BTreeMap<String, crate::kmi::Export>> {
        native_baseline(
            feature,
            &c_data(&no_sources(), &BuildSpec::default(), pins, false)?,
            baseline,
        )
    }
    use crate::build::facts::recorded;
    use crate::build::feature::ABI_DIR;
    use crate::build::generate_recorded::{answer, objects_of, render};
    use crate::build::manifest::objects::{DataDeclaration, DerivedEntry};
    use crate::infra::generated::BUILD_MARKER;
    use lunar_plugin_api::generate::{
        FeatureRequest, GenerateMode, GenerateRequest, GenerateUnitResult, GlueRequest,
    };

    /// The facts of a feature without sources.
    static NO_FACTS: std::sync::LazyLock<FeatureFacts> =
        std::sync::LazyLock::new(FeatureFacts::default);

    /// A feature without sources, for what reads none.
    fn no_sources() -> DirFacts<'static> {
        DirFacts {
            dir: Path::new(""),
            facts: &NO_FACTS,
            renames: &[],
            patches: true,
        }
    }

    /// [`object_glue`] of the feature in `dir`, by the facts the plugin read from its
    /// sources.
    fn object_glue_in(dir: &Path, spec: &BuildSpec) -> Result<BTreeMap<String, GlueNames>> {
        let facts = recorded::of_dir(dir);
        let src = DirFacts {
            dir,
            facts: &facts,
            renames: &[],
            patches: true,
        };
        object_glue(&src, spec)
    }

    /// The glue unit of an object as the plugin renders it, the position of the unit
    /// among the object's sources, and the names core checked.
    struct Rendered {
        c: String,
        index: u32,
        names: GlueNames,
    }

    /// The glue of each glue object of the feature in `dir`, checked by core and
    /// rendered by the recorded plugin.
    fn rendered_in(dir: &Path, spec: &BuildSpec) -> Result<BTreeMap<String, Rendered>> {
        let checked = object_glue_in(dir, spec)?;
        let answer = glue_answer(spec)?;
        Ok(checked
            .into_iter()
            .map(|(object, names)| {
                let leaf = format!("{object}_glue.gen.c");
                let index = answer
                    .members
                    .iter()
                    .find(|member| member.object == object && member.file == leaf)
                    .map(|member| member.index)
                    .unwrap_or_else(|| panic!("no member {leaf}"));
                let c = file(&answer, &leaf).to_string();
                (object, Rendered { c, index, names })
            })
            .collect())
    }

    /// The recorded plugin's answer for the object glue of `spec`, as staging asks for
    /// it.
    fn glue_answer(spec: &BuildSpec) -> Result<GenerateUnitResult> {
        let glue = spec
            .object
            .iter()
            .map(toml::Spanned::get_ref)
            .filter(|object| object.glue)
            .map(|object| GlueRequest {
                object: object.name.clone(),
                glue: object.derived_glue.clone().unwrap(),
            })
            .collect();
        let request = FeatureRequest {
            objects: objects_of(spec),
            glue,
            helper_header: helper_request(spec)?,
            ..FeatureRequest::default()
        };
        Ok(answer(
            GenerateMode::Module,
            GenerateRequest::Feature(request),
        ))
    }

    /// The text of the file `path` that `answer` creates.
    fn file<'a>(answer: &'a GenerateUnitResult, path: &str) -> &'a str {
        &answer
            .files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("no file {path}"))
            .text
    }

    /// Stages the generated sources of the feature `v2` staged in `dir`, whose vendor
    /// directory is `source`, as a build does: judged by core, rendered by the recorded
    /// plugin, checked and written.
    fn stage_generated(
        dir: &Path,
        source: &Path,
        v2: &mut V2Feature,
        pins: &FeaturePins,
        renames: &[(String, String)],
    ) -> Result<()> {
        let exports = judge(dir, source, v2, pins, renames)?;
        let request = FeatureRequest {
            objects: objects_of(&v2.build),
            native: exports.native,
            glue: exports.glue,
            helper_header: exports.helper_header,
            traces: Vec::new(),
        };
        render(dir, &mut v2.build, GenerateMode::Module, request)
    }

    #[test]
    fn source_baseline_replaces_the_default_when_present() {
        let dir = std::env::temp_dir().join(format!("lunar-expected-{}", std::process::id()));
        fs::create_dir_all(dir.join(ABI_DIR)).unwrap();
        fs::write(dir.join(EXPECTED), "default\n").unwrap();
        fs::write(
            dir.join("abi/expected-exports.android17-6.18.symvers"),
            "6.18\n",
        )
        .unwrap();
        let audited = expected_exports("0x12345678\tdemo\tdemo_core\tEXPORT_SYMBOL_GPL\n").unwrap();
        assert_eq!(audited["demo"].crc, "0x12345678");
        assert!(audited["demo"].namespace.is_empty());
        assert_eq!(read_expected(&dir, None).unwrap(), "default\n");
        assert_eq!(
            read_expected(&dir, Some("android17-6.18")).unwrap(),
            "6.18\n"
        );
        assert_eq!(
            read_expected(&dir, Some("android16-6.12")).unwrap(),
            "default\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The files of `dir`, relative to it.
    fn files_of(dir: &Path, relative: &str, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir.join(relative)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                files_of(dir, &path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// `text` parsed, with its glue derived from the files of `dir`, and
    /// the problems of deriving it.
    fn derived(
        dir: &Path,
        text: &str,
    ) -> (
        BuildSpec,
        Vec<crate::build::manifest::glue_scan::DeclProblem>,
    ) {
        let mut spec = BuildSpec::parse(text).unwrap();
        let mut paths = Vec::new();
        files_of(dir, "", &mut paths);
        spec.ffi_dirs = crate::build::manifest::objects::ffi_dirs(paths.iter().map(String::as_str));
        let files = recorded::files_of(dir);
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let (crates, glue) = recorded::glue(&files, &spec);
        let problems = crate::build::manifest::glue_scan::derive(
            &paths,
            &mut spec,
            &crates,
            &glue,
            Some("lunar"),
            |path| fs::read_to_string(dir.join(path)).ok(),
        )
        .unwrap();
        (spec, problems)
    }

    /// `text` parsed, with the given derived entries for each named glue
    /// object and none for the others.
    fn with_entries(text: &str, units: &[(&str, Vec<GlueEntry>)]) -> BuildSpec {
        let mut spec = BuildSpec::parse(text).unwrap();
        for object in spec.object.iter_mut().map(toml::Spanned::get_mut) {
            if object.glue {
                let entries = units
                    .iter()
                    .find(|(unit, _)| *unit == object.name)
                    .map(|(_, entries)| entries.clone())
                    .unwrap_or_default();
                object.derived_glue = Some(ObjectGlue {
                    entries: entries.into_iter().map(DerivedEntry::bare).collect(),
                    helpers: Vec::new(),
                });
            }
        }
        spec
    }

    #[test]
    fn generated_glue_owns_rust_bridges_and_preserves_c_order() {
        let dir = std::env::temp_dir().join(format!("lunar-object-glue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::create_dir_all(dir.join(ABI_DIR)).unwrap();
        fs::write(
            dir.join("leaf_a.rs"),
            "#[no_mangle]\nstatic mut state: i32 = 0;\nlunar::static_srcu!(readers);\n#[lunar::export(c_header, symbol = work, id = bridge)]\nunsafe fn handler(n: i32) -> i32 { n }\nlunar::indirect_call! { dispatch { glue: true, targets: [event] } }\n",
        )
        .unwrap();
        fs::write(
            dir.join("leaf_b.rs"),
            "#[path = \"ffi/hooks.rs\"]\nmod hooks;\n#[lunar::c_fn(event)]\nfn event_rust(count: i32) -> i32 { count }\n",
        )
        .unwrap();
        fs::write(dir.join("ffi/hooks.rs"), "#[lunar::hook(android_vh_work, symbol = worker, abi)]\npub(crate) fn handle(data: &Context) {}\n").unwrap();
        fs::write(
            dir.join("ffi/abi.h"),
            "extern int state;\nint bridge(int count);\nint dispatch(work_fn callback, int count);\nvoid worker(void *data);\nint event(int count);\nint event_rust(int count);\n",
        )
        .unwrap();
        fs::write(
            dir.join(EXPECTED),
            "0x00000001\tstate\t-\tEXPORT_SYMBOL_GPL\t\n0x00000002\tbridge\t-\tEXPORT_SYMBOL\t\n",
        )
        .unwrap();
        let build = r#"
            [[object]]
            name = "first"
            sources = ["leaf_a.rs"]
            when = "enable"
            glue = true
            [[object]]
            name = "second"
            sources = ["leaf_b.rs"]
            when = "enable"
            glue = true
        "#;
        let (spec, problems) = derived(&dir, build);
        assert!(problems.is_empty(), "{problems:?}");
        let rendered = rendered_in(&dir, &spec).unwrap();
        let first = &rendered["first"].c;
        // The includes come from the kinds of the entries and from the
        // headers that declare them.
        assert!(
            first.starts_with(&format!(
                "/* {BUILD_MARKER} */\n#include <linux/export.h>\n#include <linux/srcu.h>\n#include <linux/types.h>\n#include <lunar/rust/export.h>\n#include \"ffi/abi.h\"\n"
            )),
            "{first}"
        );
        let positions = [
            "DEFINE_SRCU(readers);",
            "EXPORT_SYMBOL_GPL(state);",
            "LUNAR_RUST_EXPORT(int, bridge, LUNAR_RUST_PROTO(int count), LUNAR_RUST_ARGS(count));",
            "return callback(count);",
        ]
        .map(|line| {
            first
                .find(line)
                .unwrap_or_else(|| panic!("{line} in {first}"))
        });
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!first.contains("worker"));
        let second = &rendered["second"].c;
        assert!(
            second.starts_with(&format!(
                "/* {BUILD_MARKER} */\n#include <lunar/rust/vh.h>\n#include \"ffi/abi.h\"\nint event(int count);\n"
            )),
            "{second}"
        );
        assert!(second.contains(
            "LUNAR_RUST_VH_AS(worker, android_vh_work, TP_PROTO(void *data), TP_ARGS(data));"
        ));
        assert!(second.contains("return event_rust(count);"));

        // A glue object without derived entries is never generated.
        let underived = BuildSpec::parse(build).unwrap();
        let error = object_glue_in(&dir, &underived).err().unwrap();
        assert!(error.to_string().contains("was not derived"), "{error}");
        fs::write(
            dir.join("ffi/orphan.rs"),
            "#[lunar::export(c_header, symbol = orphan)]\nfn handler() -> i32 { 0 }\n",
        )
        .unwrap();
        let error = object_glue_in(&dir, &spec).err().unwrap();
        assert!(error.to_string().contains("unowned Rust bridge"), "{error}");
        fs::remove_file(dir.join("ffi/orphan.rs")).unwrap();
        fs::write(dir.join("ffi/returned.c"), "int hand_written;\n").unwrap();
        let error = object_glue_in(&dir, &spec).err().unwrap();
        assert!(error.to_string().contains("hand-written C"));
        fs::remove_dir_all(dir).unwrap();
    }

    /// The kCFI readings of the glue `names` of `owner` as the plugin reports them for
    /// objects that hold what `abi/expected-glue.kcfi` expects ([`glue_golden`]): each
    /// function behind the hash 7, an indirect caller's one call checked with 9, and
    /// each target of an indirect call behind 9.
    fn glue_readings(owner: &str, names: &GlueNames, targets: &BTreeSet<String>) -> GlueOwner {
        use lunar_plugin_api::inspect::{Branch, CheckedCall, GlueFunction, IndirectCall};
        let all: BTreeSet<&String> = names.functions.union(&names.native).collect();
        let functions: Vec<GlueFunction> = all
            .iter()
            .map(|name| GlueFunction {
                name: name.to_string(),
                section: ".text".to_string(),
                offset: 4,
                prefix_hash: Some(if targets.contains(*name) { 9 } else { 7 }),
                calls: names
                    .indirect
                    .contains_key(*name)
                    .then_some(CheckedCall {
                        offset: 24,
                        hash: 9,
                    })
                    .into_iter()
                    .collect(),
            })
            .collect();
        GlueOwner {
            owner: owner.to_string(),
            names: all.iter().map(|name| name.to_string()).collect(),
            indirect: names
                .indirect
                .iter()
                .map(|(name, targets)| IndirectCall {
                    name: name.clone(),
                    targets: targets.clone(),
                })
                .collect(),
            branches: functions
                .iter()
                .filter(|f| !f.calls.is_empty())
                .map(|_| Branch {
                    section: ".text".to_string(),
                    offset: 28,
                })
                .take(1)
                .collect(),
            functions,
        }
    }

    /// The `abi/expected-glue.kcfi` of the glue `rendered` ([`glue_readings`]).
    fn glue_golden(rendered: &BTreeMap<String, GlueNames>, targets: &BTreeSet<String>) -> String {
        let mut text = String::from("# owner function entry [call]\n");
        for (owner, names) in rendered {
            for name in names.functions.union(&names.native) {
                let entry = if targets.contains(name) { 9 } else { 7 };
                let call = if names.indirect.contains_key(name) {
                    " 00000009"
                } else {
                    ""
                };
                text.push_str(&format!("{owner} {name} {entry:08x}{call}\n"));
            }
        }
        text
    }

    #[test]
    fn glue_markers_and_exports_come_before_the_plugin_s_failure_and_the_kcfi_readings() {
        let dir = std::env::temp_dir().join(format!("lunar-glue-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::create_dir_all(dir.join(ABI_DIR)).unwrap();
        // The sources of generated_glue_owns_rust_bridges_and_preserves_c_order.
        fs::write(
            dir.join("leaf_a.rs"),
            "#[no_mangle]\nstatic mut state: i32 = 0;\nlunar::static_srcu!(readers);\n#[lunar::export(c_header, symbol = work, id = bridge)]\nunsafe fn handler(n: i32) -> i32 { n }\nlunar::indirect_call! { dispatch { glue: true, targets: [event] } }\n",
        )
        .unwrap();
        fs::write(
            dir.join("leaf_b.rs"),
            "#[path = \"ffi/hooks.rs\"]\nmod hooks;\n#[lunar::c_fn(event)]\nfn event_rust(count: i32) -> i32 { count }\n",
        )
        .unwrap();
        fs::write(dir.join("ffi/hooks.rs"), "#[lunar::hook(android_vh_work, symbol = worker, abi)]\npub(crate) fn handle(data: &Context) {}\n").unwrap();
        fs::write(
            dir.join("ffi/abi.h"),
            "extern int state;\nint bridge(int count);\nint dispatch(work_fn callback, int count);\nvoid worker(void *data);\nint event(int count);\nint event_rust(int count);\n",
        )
        .unwrap();
        fs::write(
            dir.join(EXPECTED),
            "0x00000001\tstate\t-\tEXPORT_SYMBOL_GPL\t\n0x00000002\tbridge\t-\tEXPORT_SYMBOL\t\n",
        )
        .unwrap();
        let build = r#"
            [[object]]
            name = "first"
            sources = ["leaf_a.rs"]
            when = "enable"
            glue = true
            [[object]]
            name = "second"
            sources = ["leaf_b.rs"]
            when = "enable"
            glue = true
        "#;
        let (spec, problems) = derived(&dir, build);
        assert!(problems.is_empty(), "{problems:?}");
        let rendered = object_glue_in(&dir, &spec).unwrap();
        let targets: BTreeSet<String> = rendered
            .values()
            .flat_map(|names| names.indirect.values().flatten().cloned())
            .collect();
        fs::write(
            dir.join("abi/expected-glue.kcfi"),
            glue_golden(&rendered, &targets),
        )
        .unwrap();
        let symvers = dir.join("Module.symvers");
        fs::write(
            &symvers,
            "0x00000001\tstate\tfirst\tEXPORT_SYMBOL_GPL\t\n0x00000002\tbridge\tfirst\tEXPORT_SYMBOL\t\n",
        )
        .unwrap();
        let good = || InspectFacts {
            export_records: Some(Fact::Complete {
                value: ExportRecords::default(),
            }),
            export_markers: Some(Fact::Complete {
                value: ExportMarkers {
                    objects: rendered
                        .iter()
                        .map(|(owner, names)| ObjectMarkers {
                            object: owner.clone(),
                            kind: Generated::Glue,
                            file: format!("{owner}_glue.gen.o"),
                            names: names.exports.keys().cloned().collect(),
                        })
                        .collect(),
                },
            }),
            glue_kcfi: Some(Fact::Complete {
                value: GlueKcfi {
                    owners: rendered
                        .iter()
                        .map(|(owner, names)| glue_readings(owner, names, &targets))
                        .collect(),
                },
            }),
            ..InspectFacts::default()
        };
        let facts = recorded::of_dir(&dir);
        let check = |inspected: Option<ExportFacts<'_>>| {
            let read = Read {
                id: "tests/demo",
                facts: inspected,
            };
            check_object_glue(&dir, &facts, &symvers, &spec, None, &read)
        };
        assert_eq!(check(passed(&good())).unwrap(), 2);
        // The plugin's checks of the glue objects failed: the build stops at the
        // feature with the chain, once the markers and the final exports agree.
        let failure = gate_failure(&[
            "first object glue",
            "missing Rust function x in owning leaf",
        ]);
        let failed = |facts: &InspectFacts| {
            check(Some(ExportFacts {
                facts,
                failure: Some(&failure),
            }))
            .unwrap_err()
        };
        let error = failed(&good());
        assert_eq!(
            format!("{error:#}"),
            "first object glue: missing Rust function x in owning leaf"
        );
        assert_eq!(
            crate::infra::error::error_report(&error).at.as_deref(),
            Some("tests/demo")
        );
        let mut unmarked = good();
        if let Some(Fact::Complete { value }) = &mut unmarked.export_markers {
            value.objects[0].names.pop();
        }
        let error = failed(&unmarked).to_string();
        assert!(
            error.contains("first: compiled export marker coverage differs"),
            "{error}"
        );
        let error = check(passed(&unmarked)).unwrap_err().to_string();
        assert!(
            error.contains("first: compiled export marker coverage differs"),
            "{error}"
        );
        // A marker of no export of the glue fails too.
        let mut overmarked = good();
        if let Some(Fact::Complete { value }) = &mut overmarked.export_markers {
            value.objects[0].names.push("extra".to_string());
        }
        let error = check(passed(&overmarked)).unwrap_err().to_string();
        assert!(
            error.contains("first: compiled export marker coverage differs"),
            "{error}"
        );
        // A glue object with a second generated member (the trace unit) has the
        // markers of both entries joined: a stray marker in either entry fails, and
        // the markers may be split between them.
        let traced = |glue: &dyn Fn(&mut Vec<String>), trace: &[&str]| {
            let mut facts = good();
            if let Some(Fact::Complete { value }) = &mut facts.export_markers {
                glue(&mut value.objects[0].names);
                let mut entry = value.objects[0].clone();
                entry.file = "lunar_traces.gen.o".to_string();
                entry.names = trace.iter().map(|n| n.to_string()).collect();
                value.objects.insert(1, entry);
            }
            facts
        };
        assert_eq!(check(passed(&traced(&|_| {}, &[]))).unwrap(), 2);
        let mut split = traced(&|_| {}, &[]);
        if let Some(Fact::Complete { value }) = &mut split.export_markers {
            let last = value.objects[0].names.pop().expect("first exports");
            value.objects[1].names.push(last);
        }
        assert_eq!(check(passed(&split)).unwrap(), 2);
        for facts in [
            traced(&|names| names.push("stray".to_string()), &[]),
            traced(&|_| {}, &["stray"]),
        ] {
            let error = check(passed(&facts)).unwrap_err().to_string();
            assert!(
                error.contains("first: compiled export marker coverage differs"),
                "{error}"
            );
        }
        // A feature handed to no plugin has no markers.
        let error = check(None).unwrap_err().to_string();
        assert!(
            error.contains("first: compiled export marker coverage differs"),
            "{error}"
        );
        // The kCFI readings against the golden and the glue's functions and calls.
        let readings = |change: &dyn Fn(&mut GlueOwner)| {
            let mut facts = good();
            if let Some(Fact::Complete { value }) = &mut facts.glue_kcfi {
                change(&mut value.owners[0]);
            }
            facts
        };
        for (facts, expected) in [
            (
                readings(&|owner| owner.functions[0].prefix_hash = Some(8)),
                "kCFI entry mismatch",
            ),
            (
                readings(&|owner| {
                    owner.names.pop();
                }),
                "first: the glue kCFI readings are of",
            ),
            (
                readings(&|owner| owner.indirect.clear()),
                "first: the glue kCFI readings have the indirect calls {}",
            ),
        ] {
            let error = check(passed(&facts)).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
        // The final exports against the baseline and the owner, before the
        // plugin's failure and the kCFI readings: a CRC that differs, the
        // export from another glue object, or no row of it fails with its own
        // message.
        let unread = readings(&|owner| owner.functions[0].prefix_hash = Some(8));
        for (rows, expected) in [
            (
                "0x00000001\tstate\tfirst\tEXPORT_SYMBOL_GPL\t\n0x00000003\tbridge\tfirst\tEXPORT_SYMBOL\t\n",
                "bridge: final CRC/GPL/namespace differs from baseline",
            ),
            (
                "0x00000001\tstate\tfirst\tEXPORT_SYMBOL_GPL\t\n0x00000002\tbridge\tsecond\tEXPORT_SYMBOL\t\n",
                "bridge: authoritative export owner differs from first",
            ),
            (
                "0x00000001\tstate\tfirst\tEXPORT_SYMBOL_GPL\t\n",
                "missing authoritative export bridge",
            ),
        ] {
            fs::write(&symvers, rows).unwrap();
            let error = failed(&unread).to_string();
            assert!(error.contains(expected), "{expected}: {error}");
            let error = check(passed(&unread)).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// The build description of [`write_mixed_glue`].
    const MIXED_GLUE: &str = r#"
            [[object]]
            name = "mixed"
            sources = ["before.c", "leaf.rs"]
            when = "enable"
            glue = true
        "#;

    /// Writes a feature in `dir` with one mixed glue object (a C source and a Rust leaf)
    /// whose glue has an entry of each kind, and a prefixed parameter.
    fn write_mixed_glue(dir: &Path) {
        fs::write(dir.join("before.c"), "").unwrap();
        fs::write(
            dir.join("leaf.rs"),
            r#"#[no_mangle]
static mut window: u32 = 0;
#[no_mangle]
static floor: i32 = 0;
#[no_mangle]
static mut names: [*const u8; 4] = [core::ptr::null(); 4];
#[no_mangle]
static cpu_state: u32 = 0;
#[no_mangle]
static mut shared: u32 = 0;
#[cfg(CONFIG_UNSET)]
#[no_mangle]
static mut skipped: u32 = 0;
#[no_mangle]
extern "C" fn tick(cpu: i32) {}
#[lunar::c_fn(entry)]
fn rust_entry() {}
#[lunar::export(c_header)]
fn set_boost(boost: bool) -> i32 { 0 }
lunar::params! { LIMIT: i32 { perm: root_read, prefix: mixed }, }
fn fire() {
    unsafe { rust_do_trace_boost_changed(0, true) }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("ffi/abi.h"),
            r#"/* Feature declarations. */
#define EXTENT 4
extern char *names[4];
extern const int floor;
extern unsigned int window __read_mostly;
DECLARE_PER_CPU(struct cpu_state, cpu_state);
extern unsigned int shared;
extern unsigned int skipped;
void tick(int cpu);
void rust_entry(void);
int set_boost(bool boost);
void entry(void);
void rust_do_trace_boost_changed(int cpu,
				 bool on);
"#,
        )
        .unwrap();
        fs::write(
            dir.join(EXPECTED),
            "0x00000001\tshared\t-\tEXPORT_SYMBOL_GPL\t\n0x00000002\tset_boost\t-\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
    }

    #[test]
    fn derived_glue_renders_by_kind_with_a_data_layout() {
        let dir = std::env::temp_dir().join(format!("lunar-glue-kinds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::create_dir_all(dir.join(ABI_DIR)).unwrap();
        write_mixed_glue(&dir);
        let build = MIXED_GLUE;
        let (spec, problems) = derived(&dir, build);
        assert!(problems.is_empty(), "{problems:?}");
        let rendered = rendered_in(&dir, &spec).unwrap();
        let c = &rendered["mixed"].c;
        assert!(
            c.starts_with(&format!(
                "/* {BUILD_MARKER} */\n#include <linux/export.h>\n#include <linux/types.h>\n#include <linux/version.h>\n#include <lunar/rust/export.h>\n#include \"ffi/abi.h\"\n"
            )),
            "{c}"
        );
        assert_eq!(c.matches("#include").count(), 5, "{c}");
        assert!(!c.contains("module_param(") && !c.contains("MODULE_PARM_DESC"));
        let order = [
            "rust_entry();",
            "typeof(cpu_state), struct cpu_state",
            "typeof(floor), const int",
            "typeof(names), char *[4]",
            "EXPORT_SYMBOL_GPL(shared);",
            "typeof(window), unsigned int",
            "LUNAR_RUST_EXPORT_GPL(int, set_boost",
            "void tick(int cpu);",
            "void rust_do_trace_boost_changed(int cpu, bool on);",
            "__do_trace_boost_changed(cpu, on);",
            concat!(
                "static const u64 lunar_data_layout[] __used __section(\".discard.lunar_data_layout\") = {\n",
                "\tsizeof(cpu_state), __alignof__(cpu_state),\n",
                "\tsizeof(floor), __alignof__(floor),\n",
                "\tsizeof(names), __alignof__(names),\n",
                "\tsizeof(shared), __alignof__(shared),\n",
                "\tsizeof(window), __alignof__(window),\n",
                "};\n"
            ),
        ];
        let positions: Vec<usize> = order
            .iter()
            .map(|needle| c.find(needle).unwrap_or_else(|| panic!("{needle} in {c}")))
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{c}");
        assert!(
            !c.contains("skipped") && !c.contains("void rust_entry(void);"),
            "{c}"
        );
        let names = &rendered["mixed"].names;
        assert!(names.exports.contains_key("shared") && names.exports.contains_key("set_boost"));
        assert!(names.native.contains("tick"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn native_glue_takes_a_function_typedef_declaration() {
        let spec = with_entries(
            "[[object]]\nname = \"one\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\nglue = true\n",
            &[(
                "one",
                vec![
                    GlueEntry::Native {
                        prototype: "proc_handler sched_handler".into(),
                    },
                    GlueEntry::Declared {
                        data: DataDeclaration::parse("u8 levels[NR_LEVELS * 2]").unwrap(),
                        export: None,
                    },
                ],
            )],
        );
        let object = spec.object[0].get_ref();
        let names = glue_names("one", object.derived_glue.as_ref().unwrap()).unwrap();
        assert!(names.native.contains("sched_handler"));
        let answer = glue_answer(&spec).unwrap();
        let c = file(&answer, "one_glue.gen.c");
        assert!(c.contains("proc_handler sched_handler;\n"));
        assert!(c.contains("typeof(levels), u8[NR_LEVELS * 2]"), "{c}");
        assert!(native_declaration("proc_handler sched_handler").is_ok());
        assert!(native_declaration("int f(int a)").is_ok());
        assert!(native_declaration("int f(int)").is_err());
        assert!(native_declaration("const proc_handler x").is_err());
    }

    #[test]
    fn mixed_glue_requires_a_c_source_inventory_and_goes_before_the_leaf() {
        let dir = std::env::temp_dir().join(format!("lunar-mixed-glue-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for file in ["before.c", "after.c", "disabled.c", "leaf.rs"] {
            fs::write(dir.join(file), "").unwrap();
        }
        let build = r#"
            [flags]
            not_built = ["disabled.c"]
            [[object]]
            name = "mixed"
            sources = ["before.c", "leaf.rs", "after.c"]
            when = "enable"
            glue = true
        "#;
        let entries = || {
            vec![(
                "mixed",
                vec![GlueEntry::Callback {
                    prototype: "void entry(void)".into(),
                    target: "rust_entry".into(),
                    args: None,
                }],
            )]
        };
        let spec = with_entries(build, &entries());
        let rendered = rendered_in(&dir, &spec).unwrap();
        assert!(rendered["mixed"].c.contains("rust_entry();"));
        let object = spec.object[0].get_ref();
        assert_eq!(glue_rust_leaf(object).unwrap(), ("leaf.rs", true));
        assert_eq!(rendered["mixed"].index, 1);
        // A Rust object takes its unit after its leaf.
        let rust = with_entries(
            &build
                .replace("\"before.c\", \"leaf.rs\", \"after.c\"", "\"leaf.rs\"")
                .replace("not_built = [\"disabled.c\"]", ""),
            &entries(),
        );
        let object = rust.object[0].get_ref();
        assert_eq!(glue_rust_leaf(object).unwrap(), ("leaf.rs", false));
        let answer = glue_answer(&rust).unwrap();
        assert_eq!(answer.members[0].file, "mixed_glue.gen.c");
        assert_eq!(answer.members[0].index, 1);

        for (from, to, expected) in [
            (
                "\"before.c\", \"leaf.rs\", \"after.c\"",
                "\"leaf.rs\"",
                "own all its sources",
            ),
            ("\"before.c\"", "\"before.S\"", "distinct Rust leaf"),
            (
                "\"leaf.rs\", \"after.c\"",
                "\"leaf.rs\", \"other.rs\", \"after.c\"",
                "distinct Rust leaf",
            ),
            ("\"leaf.rs\"", "\"mixed.rs\"", "distinct Rust leaf"),
            (
                "\"disabled.c\"",
                "\"before.c\"",
                "duplicate or invalid excluded C",
            ),
            ("\"disabled.c\"", "\"missing.c\"", "feature-local C file"),
            (", \"after.c\"", "", "undeclared hand-written C"),
        ] {
            let invalid = with_entries(&build.replace(from, to), &entries());
            let error = object_glue_in(&dir, &invalid).err().unwrap().to_string();
            assert!(error.contains(expected), "{from}: {error}");
        }
        fs::write(dir.join("leaf.c"), "").unwrap();
        let invalid = with_entries(&build.replace("disabled.c", "leaf.c"), &entries());
        assert!(
            object_glue_in(&dir, &invalid)
                .err()
                .unwrap()
                .to_string()
                .contains("duplicate or invalid excluded C")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn glue_checks_the_forms_of_its_entries() {
        let dir = std::env::temp_dir().join(format!("lunar-glue-forms-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("anchor.c"), "").unwrap();
        let text = r#"
            [[object]]
            name = "mixed"
            sources = ["anchor.c", "leaf.rs"]
            when = "enable"
            glue = true
        "#;
        // The entries with every string passed through `fix`.
        let entries = |fix: &dyn Fn(&str) -> String| {
            vec![(
                "mixed",
                vec![
                    GlueEntry::AtomicNotifierHead {
                        name: fix("notifiers"),
                    },
                    GlueEntry::PercpuSpinlock { name: fix("locks") },
                    GlueEntry::PercpuRwlock {
                        name: fix("rwlocks"),
                    },
                    GlueEntry::Callback {
                        prototype: fix("void entry(void)"),
                        target: fix("rust_entry"),
                        args: None,
                    },
                    GlueEntry::Declared {
                        data: DataDeclaration::parse(&fix("int counts[8]")).unwrap(),
                        export: None,
                    },
                    GlueEntry::Native {
                        prototype: fix("void fast(int cpu)"),
                    },
                    GlueEntry::Trace {
                        event: fix("event"),
                        prototype: fix("void rust_do_trace_event(int value)"),
                    },
                    GlueEntry::Indirect {
                        prototype: "int call(call_fn cb, int size)".into(),
                        args: Some(vec![GlueArg::Parameter(fix("size")), GlueArg::Integer(0)]),
                        targets: Vec::new(),
                    },
                ],
            )]
        };
        let spec = with_entries(text, &entries(&|s| s.to_string()));
        let rendered = rendered_in(&dir, &spec).unwrap();
        let unit = &rendered["mixed"];
        assert!(
            unit.c.contains(
                "#include <linux/notifier.h>\n#include <linux/percpu.h>\n#include <linux/spinlock.h>\n#include <linux/types.h>\n#include <linux/version.h>\nATOMIC_NOTIFIER_HEAD(notifiers);"
            ),
            "{}",
            unit.c
        );
        assert!(unit.c.contains("rust_entry();"));
        assert_eq!(unit.names.native, BTreeSet::from(["fast".into()]));
        assert!(unit.names.exports.is_empty());
        assert!(unit.c.contains("void fast(int cpu);"));
        assert!(!unit.c.contains("void fast(int cpu)\n"));
        assert!(unit.c.contains("__rust_do_trace_event(value);"));
        assert!(unit.c.contains("return cb(size, 0);"));
        assert!(unit.c.contains("typeof(counts), int[8]"));
        assert!(unit.c.contains("ATOMIC_NOTIFIER_HEAD(notifiers);"));
        assert!(unit.names.storage.contains("notifiers"));
        assert!(unit.c.contains("DEFINE_PER_CPU(spinlock_t, locks)"));
        assert!(unit.c.contains("DEFINE_PER_CPU(rwlock_t, rwlocks);"));
        assert!(unit.c.contains(".discard.lunar_rwlock_layout"));
        assert!(unit.c.contains("sizeof(rwlock_t), __alignof__(rwlock_t)"));
        assert!(!unit.c.contains("module_param("));
        for (from, to, expected) in [
            (
                "void fast(int cpu)",
                "void entry(void)",
                "duplicate glue declaration entry",
            ),
            (
                "void rust_do_trace_event",
                "void rust_do_trace_other",
                "invalid C trace bridge",
            ),
            ("notifiers", "invalid-name", "invalid atomic notifier head"),
            ("size", "other", "unknown forwarded parameter"),
            ("locks", "counts", "duplicate glue declaration"),
        ] {
            let fix = |s: &str| s.replace(from, to);
            let invalid = with_entries(&text.replace(from, to), &entries(&fix));
            let error = object_glue_in(&dir, &invalid).err().unwrap();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
        // An object with glue that derives nothing is refused.
        let empty = with_entries(text, &[]);
        let error = object_glue_in(&dir, &empty).err().unwrap();
        assert!(
            format!("{error:#}").contains("define or name no glue; remove glue = true"),
            "{error:#}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn helpers_are_defined_by_the_unit_and_declared_to_bindgen() {
        let dir = std::env::temp_dir().join(format!("lunar-glue-helpers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::write(
            dir.join("main.rs"),
            "lunar::static_srcu!(readers);\n#[no_mangle]\nextern \"C\" fn tick(cpu: i32) {}\n",
        )
        .unwrap();
        fs::write(dir.join("ffi/mod.rs"), "").unwrap();
        fs::write(dir.join("ffi/a.h"), "void tick(int cpu);\n").unwrap();
        fs::write(
            dir.join("ffi/z.h"),
            "#ifndef __BINDGEN__\nLUNAR_RUST_HELPER int zeta(int a) { return a; }\n#endif\nLUNAR_RUST_HELPER void alpha(void) {}\n",
        )
        .unwrap();
        let build = r#"
            [rust]
            bindgen = { header = "ffi/a.h", functions = ["state_read"] }
            [[object]]
            name = "one"
            sources = ["main.rs"]
            when = "enable"
            glue = true
        "#;
        let (spec, problems) = derived(&dir, build);
        assert!(problems.is_empty(), "{problems:?}");
        let rendered = rendered_in(&dir, &spec).unwrap();
        let c = &rendered["one"].c;
        assert!(
            c.starts_with(&format!(
                "/* {BUILD_MARKER} */\n#define LUNAR_RUST_HELPER_DEFINE\n#pragma clang diagnostic push\n#pragma clang diagnostic ignored \"-Wmissing-prototypes\"\n#include <linux/srcu.h>\n#include \"ffi/a.h\"\n#include \"ffi/z.h\"\n#pragma clang diagnostic pop\nDEFINE_SRCU(readers);\nvoid tick(int cpu);\n"
            )),
            "{c}"
        );
        // The kCFI gate covers the helpers as functions of the unit.
        assert_eq!(
            rendered["one"].names.functions,
            BTreeSet::from(["alpha".to_string(), "zeta".into()])
        );
        assert_eq!(
            file(&glue_answer(&spec).unwrap(), HELPER_BINDGEN_HEADER),
            format!(
                "/* {BUILD_MARKER} */\n#include \"ffi/a.h\"\nvoid alpha(void);\nint zeta(int a);\n"
            )
        );
        // A helper with the name of an entry, the generated input written
        // in the feature or listed as generated, and no bindgen are refused.
        let mut twice = spec.clone();
        twice.object[0]
            .get_mut()
            .derived_glue
            .as_mut()
            .unwrap()
            .helpers[0]
            .name = "tick".into();
        let error = object_glue_in(&dir, &twice).err().unwrap();
        assert!(
            format!("{error:#}").contains("duplicate glue declaration tick"),
            "{error:#}"
        );
        let mut generated = spec.clone();
        generated.flags.generated = vec![HELPER_BINDGEN_HEADER.into()];
        let error = object_glue_in(&dir, &generated).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("colliding generated bindgen input"),
            "{error}"
        );
        fs::write(dir.join(HELPER_BINDGEN_HEADER), "").unwrap();
        let error = object_glue_in(&dir, &spec).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("colliding generated bindgen input"),
            "{error}"
        );
        fs::remove_file(dir.join(HELPER_BINDGEN_HEADER)).unwrap();
        let mut unbound = spec.clone();
        unbound.rust.as_mut().unwrap().bindgen = None;
        let error = object_glue_in(&dir, &unbound).err().unwrap();
        assert!(error.to_string().contains("no [rust] bindgen"), "{error}");

        // Generating writes the unit and the bindgen input; without helpers
        // there is no input.
        let mut v2 = V2Feature {
            id: "tests/demo".into(),
            manifest: crate::build::manifest::Manifest::parse(
                "name = \"Demo\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[preset]\nenable = \"m\"\n",
            )
            .unwrap(),
            options: crate::build::manifest::Options::parse(
                "tests/demo",
                "[enable]\ntype = \"tristate\"\n",
            )
            .unwrap(),
            build: spec.clone(),
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Default::default(),
        };
        let staged = dir.join("staged");
        fs::create_dir_all(&staged).unwrap();
        stage_generated(&staged, &dir, &mut v2, &FeaturePins::default(), &[]).unwrap();
        assert_eq!(
            v2.build.object[0].get_ref().sources,
            ["main.rs", "one_glue.gen.c"]
        );
        assert_eq!(
            fs::read_to_string(staged.join("one_glue.gen.c")).unwrap(),
            *c
        );
        assert!(
            fs::read_to_string(staged.join(HELPER_BINDGEN_HEADER))
                .unwrap()
                .ends_with("int zeta(int a);\n")
        );
        fs::remove_dir_all(&staged).unwrap();
        fs::create_dir_all(&staged).unwrap();
        v2.build = spec;
        v2.build.object[0]
            .get_mut()
            .derived_glue
            .as_mut()
            .unwrap()
            .helpers
            .clear();
        stage_generated(&staged, &dir, &mut v2, &FeaturePins::default(), &[]).unwrap();
        assert!(!staged.join(HELPER_BINDGEN_HEADER).exists());
        assert!(
            !fs::read_to_string(staged.join("one_glue.gen.c"))
                .unwrap()
                .contains("LUNAR_RUST_HELPER_DEFINE")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn generated_data_export_rejects_another_c_type() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        for (c_type, expected) in [
            ("unsigned int", None),
            ("int", Some("C type")),
            ("unsigned long", Some("C type")),
        ] {
            let spec = with_entries(
                "[[object]]\nname = \"example\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\nglue = true\n",
                &[(
                    "example",
                    vec![GlueEntry::Declared {
                        data: DataDeclaration::parse(&format!("{c_type} example")).unwrap(),
                        export: Some(true),
                    }],
                )],
            );
            let object = spec.object[0].get_ref();
            glue_names("example", object.derived_glue.as_ref().unwrap()).unwrap();
            let answer = glue_answer(&spec).unwrap();
            // The kernel headers are not there; the input defines what they
            // would.
            let body: String = file(&answer, "example_glue.gen.c")
                .lines()
                .filter(|line| !line.starts_with("#include"))
                .map(|line| format!("{line}\n"))
                .collect();
            let mut compiler = Command::new("cc")
                .args(["-std=gnu11", "-fsyntax-only", "-x", "c", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = compiler.stdin.take().unwrap();
            writeln!(
                input,
                "typedef unsigned long long u64;\n#define __used\n#define __section(s)\n#define EXPORT_SYMBOL_GPL(symbol)\nextern unsigned int example;\n{body}"
            )
            .unwrap();
            drop(input);
            let output = compiler.wait_with_output().unwrap();
            assert_eq!(output.status.success(), expected.is_none(), "{c_type}");
            if let Some(message) = expected {
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains(&format!("example: data export {message}"))
                );
            }
        }
    }

    #[test]
    fn mixed_c_data_export_checks_elf_kind_size_marker_and_stock_baseline() {
        use object::write::{Object, StandardSection, Symbol, SymbolSection};
        use object::{
            Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope,
        };
        for (kind, size, marker, accepted) in [
            (SymbolKind::Data, 4, true, true),
            (SymbolKind::Data, 8, true, false),
            (SymbolKind::Text, 4, true, false),
            (SymbolKind::Data, 4, false, false),
        ] {
            let mut elf = Object::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
            let section = elf.section_id(StandardSection::Data);
            elf.append_section_data(section, &[0; 16], 8);
            for name in
                std::iter::once("demo_state").chain(marker.then_some("__export_symbol_demo_state"))
            {
                elf.add_symbol(Symbol {
                    name: name.as_bytes().to_vec(),
                    value: 0,
                    size,
                    kind,
                    scope: SymbolScope::Dynamic,
                    weak: false,
                    section: SymbolSection::Section(section),
                    flags: SymbolFlags::None,
                });
            }
            let bytes = elf.write().unwrap();
            let object = object::File::parse(bytes.as_slice()).unwrap();
            assert_eq!(check_c_data(&object, "demo_state", 4).is_ok(), accepted);
        }
        let feature = "tests/demo";
        let pins = data_pins("demo_state", "demo_runtime.c", 4, "0x1a2b3c4d");
        let stock = expected_exports("0x1a2b3c4d\tdemo_state\t-\tEXPORT_SYMBOL_GPL\t\n").unwrap();
        assert!(
            approved_baseline(feature, &stock, &pins)
                .unwrap()
                .is_empty()
        );
        // Without the vendor's entry the row is a native export again.
        assert_eq!(
            approved_baseline(feature, &stock, &FeaturePins::default())
                .unwrap()
                .len(),
            1
        );
        assert!(approved_baseline(feature, &BTreeMap::new(), &pins).is_err());
        for changed in [
            "0x1a2b3c4c\tdemo_state\t-\tEXPORT_SYMBOL_GPL\t\n",
            "0x1a2b3c4d\tdemo_state\t-\tEXPORT_SYMBOL\t\n",
            "0x1a2b3c4d\tdemo_state\t-\tEXPORT_SYMBOL_GPL\tOTHER\n",
        ] {
            assert!(
                approved_baseline(feature, &expected_exports(changed).unwrap(), &pins).is_err()
            );
        }
        // The entry is checked like a declaration: an invalid source, size or CRC fails.
        for bad in [
            data_pins("demo_state", "../x.c", 4, "0x1a2b3c4d"),
            data_pins("demo_state", "x.h", 4, "0x1a2b3c4d"),
            data_pins("demo_state", "x.c", 0, "0x1a2b3c4d"),
            data_pins("demo_state", "x.c", 4, "0x1A2B3C4D"),
            data_pins("1state", "x.c", 4, "0x1a2b3c4d"),
        ] {
            assert!(
                c_data(&no_sources(), &BuildSpec::default(), &bad, false).is_err(),
                "{bad:?}"
            );
        }
    }

    /// The pins of a feature whose vendor approves one C data export.
    fn data_pins(name: &str, source: &str, size: u64, crc: &str) -> FeaturePins {
        FeaturePins {
            c_data: [(
                name.to_string(),
                crate::allow::CDataPin {
                    source: source.into(),
                    size,
                    crc: crc.into(),
                },
            )]
            .into(),
            ..FeaturePins::default()
        }
    }

    /// The pins of a feature whose vendor approves CRC pins.
    fn crc_pins(pins: &[(&str, &str)]) -> FeaturePins {
        FeaturePins {
            crc: pins
                .iter()
                .map(|(name, crc)| (name.to_string(), crc.to_string()))
                .collect(),
            ..FeaturePins::default()
        }
    }

    #[test]
    fn another_feature_cannot_reuse_c_data_exception() {
        // The exception belongs to the feature whose pins it is in; a build hands every
        // other feature, a nested ID included, its own (here: none).
        let stock = expected_exports("0x1a2b3c4d\tdemo_state\t-\tEXPORT_SYMBOL_GPL\t\n").unwrap();
        let mut all = crate::kmi::pins::Pins::default();
        let owner = "tests/demo";
        let nested = "other/tests/demo";
        assert!(crate::config::is_feature_id(nested));
        assert!(all.feature(nested).is_empty());
        all = crate::kmi::pins::Pins::from_entries(&[crate::allow::Entry {
            kind: crate::allow::Kind::Pin,
            check: crate::allow::C_DATA_EXPORT.into(),
            scope: owner.into(),
            item: None,
            reason: "r".into(),
            expires: crate::allow::Expiry::Never,
            permanent_reason: None,
            reviewed: None,
            value: None,
            items: BTreeMap::new(),
            pins: Some(crate::allow::PinItems::CData(
                data_pins("demo_state", "x.c", 4, "0x1a2b3c4d").c_data,
            )),
            vendor: Some("lunar".into()),
            file: "allow/kmi.toml".into(),
            line: Some(1),
            standard_reasons: Default::default(),
        }]);
        let baseline = approved_baseline(nested, &stock, all.feature(nested)).unwrap();
        assert_eq!(baseline, stock);
        assert!(check_declarations(&BTreeMap::new(), &baseline, all.feature(nested)).is_err());
        assert!(approved_baseline("/vendor/tests/demo", &stock, all.feature(owner)).is_err());
        assert!(
            approved_baseline(owner, &stock, all.feature(owner))
                .unwrap()
                .is_empty()
        );
    }

    /// The export that `source` declares, as the plugin derives it in the names of its Rust
    /// root `main.rs`, which holds the Rust text `root` before it.
    fn derived_export(source: &str, root: &str) -> Result<Export> {
        let text = format!("{root}\n{source}");
        let paths = ["main.rs".to_string()];
        let spec = crate::plugin::scan_facts::unit_spec("core/x", &paths, None);
        let facts = recorded::facts(&[("main.rs", &text)], spec.as_ref());
        let exports = facts.native_exports.expect("the export facts are complete");
        let derived = exports.roots[0]
            .exports
            .last()
            .context("no native export")?;
        Ok(parsed(&derived.export)?.clone())
    }

    #[test]
    fn rustc_rejects_wrong_integer_pointer_and_return_types() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("lunar-export-types-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let export = derived_export(
            "#[lunar::export(gpl, symbol = demo)] fn on_demo(p: &Task, n: u32) -> i32 { 0 }",
            "use lunar::task::Task;\n",
        )
        .unwrap();
        for (label, signature, success) in [
            (
                "correct",
                "*mut lunar::bindings::task_struct, u32) -> i32",
                true,
            ),
            (
                "integer-width",
                "*mut lunar::bindings::task_struct, u64) -> i32",
                false,
            ),
            (
                "pointer-type",
                "*mut lunar::bindings::cpumask, u32) -> i32",
                false,
            ),
            (
                "return-type",
                "*mut lunar::bindings::task_struct, u32) -> u64",
                false,
            ),
        ] {
            // Compile the same independently generated function type and bridge assignment as
            // staging + `#[lunar::export]` use. Rustc must check pointee identity as well as ABI width.
            let source = format!(
                "#![allow(non_camel_case_types, dead_code)]\nmod lunar {{ pub mod bindings {{ pub enum task_struct {{}} pub enum cpumask {{}} }} }}\ntype Expected = extern \"C\" fn({}) -> {};\nextern \"C\" fn bridge(_: {} {{ loop {{}} }}\nconst _: Expected = bridge;\n",
                export.rust_args.join(", "),
                export.rust_ret,
                signature.replace(", ", ", _: ")
            );
            let input = dir.join(format!("{label}.rs"));
            fs::write(&input, source).unwrap();
            let output = Command::new("rustc")
                .args(["--crate-type=lib", "--emit=metadata"])
                .arg(&input)
                .arg("-o")
                .arg(dir.join(format!("{label}.rmeta")))
                .output()
                .expect("rustc is required for native export type tests");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), success, "{label}: {stderr}");
            if !success {
                assert!(stderr.contains("E0308"), "{label}: {stderr}");
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn committed_crcs_kinds_names_and_namespaces_are_mandatory() {
        let e = derived_export(
            "#[lunar::export(gpl, namespace = \"TEST\")] fn demo(n: i32) -> i32 { n }",
            "",
        )
        .unwrap();
        let declarations = BTreeMap::from([(e.name.clone(), e)]);
        let baseline = expected_exports("0x12345678\tdemo\t-\tEXPORT_SYMBOL_GPL\tTEST\n").unwrap();
        assert!(
            check_symvers(
                &declarations,
                &baseline,
                "0x12345678\tdemo\tm\tEXPORT_SYMBOL_GPL\tTEST\n",
                &FeaturePins::default()
            )
            .is_ok()
        );
        for actual in [
            "0x12345679\tdemo\tm\tEXPORT_SYMBOL_GPL\tTEST\n",
            "0x12345678\tdemo\tm\tEXPORT_SYMBOL\tTEST\n",
            "0x12345678\tdemo\tm\tEXPORT_SYMBOL_GPL\tOTHER\n",
            "0x12345678\textra\tm\tEXPORT_SYMBOL_GPL\tTEST\n",
        ] {
            assert!(
                check_symvers(&declarations, &baseline, actual, &FeaturePins::default()).is_err(),
                "{actual}"
            );
        }
        let mut changed = declarations.clone();
        changed.get_mut("demo").unwrap().gpl = false;
        assert!(check_declarations(&changed, &baseline, &FeaturePins::default()).is_err());
        changed = declarations.clone();
        changed.insert(
            "extra".into(),
            derived_export(
                "#[lunar::export(gpl, namespace = \"TEST\")] fn extra() -> i32 { 0 }",
                "",
            )
            .unwrap(),
        );
        assert!(check_declarations(&changed, &baseline, &FeaturePins::default()).is_err());
        for invalid in [
            "",
            "nonsense",
            "0x12345678\tdemo\t-\tEXPORT_SYMBOL_GPL\tTEST\n0x12345678\tdemo\t-\tEXPORT_SYMBOL_GPL\tTEST\n",
        ] {
            assert!(expected_exports(invalid).is_err());
        }
    }

    /// A relocatable aarch64 object with the given global data symbols.
    fn test_object(symbols: &[(&str, u64)]) -> Vec<u8> {
        kabi_object(symbols, b"")
    }

    /// [`test_object`] with the section of kABI rules holding `rules`, when not empty.
    fn kabi_object(symbols: &[(&str, u64)], rules: &[u8]) -> Vec<u8> {
        use object::write::{Object, StandardSection, Symbol, SymbolSection};
        use object::{
            Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind,
            SymbolScope,
        };
        let mut elf = Object::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        if !rules.is_empty() {
            let section = elf.add_section(
                Vec::new(),
                KABI_RULES_SECTION.as_bytes().to_vec(),
                SectionKind::Other,
            );
            elf.append_section_data(section, rules, 1);
        }
        let data = elf.section_id(StandardSection::Data);
        elf.append_section_data(data, &[0; 16], 8);
        for &(name, size) in symbols {
            elf.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: 0,
                size,
                kind: SymbolKind::Data,
                scope: SymbolScope::Dynamic,
                weak: false,
                section: SymbolSection::Section(data),
                flags: SymbolFlags::None,
            });
        }
        elf.write().unwrap()
    }

    const TWO_OBJECTS: &str = r#"
        [rust]
        [[object]]
        name = "arch"
        sources = ["arch/main.rs", "ffi/scmi.c"]
        when = "enable"
        [[object]]
        name = "policy"
        sources = ["policy/main.rs"]
        when = "enable"
    "#;
    const ARCH_ROOT: &str = "#[path = \"../ffi/mod.rs\"]\nmod ffi;\n";
    const POLICY_ROOT: &str = "#[path = \"../ffi/policy.rs\"]\nmod ffi;\n";
    const WRITE: &str = r#"#[lunar::export(gpl)] fn demo_write(partid: u32) {}"#;
    const WRITE_BASELINE: &str = "0x12345678\tdemo_write\t-\tEXPORT_SYMBOL_GPL\t\n";

    /// The record of [`WRITE`] in the object `object`, as the plugin reads it, with the
    /// Rust type `param` of its parameter and the `#[crc_pin]` `pin`.
    fn write_record(object: &str, param: &str, pin: &str) -> ExportRecord {
        ExportRecord {
            object: object.to_string(),
            name: "demo_write".to_string(),
            gpl: true,
            namespace: String::new(),
            pin: pin.to_string(),
            signature: ExportSignature {
                params: vec![lunar_plugin_api::scan::Typed {
                    c: None,
                    rust: param.to_string(),
                }],
                ret: lunar_plugin_api::scan::Typed {
                    c: None,
                    rust: String::new(),
                },
            },
        }
    }

    /// The objects of the Rust roots of [`TWO_OBJECTS`], by their staged names.
    const TWO_ROOTS: [&str; 2] = ["arch/arch_main.o", "policy/policy_main.o"];

    /// The export facts of a feature whose Rust roots are in `roots`, as the plugin reads
    /// them: the records `records` and, for each `(object, file, names)` of `markers`, the
    /// native export markers `names` that `file` defines.
    fn native_facts(
        roots: &[&str],
        records: Vec<ExportRecord>,
        markers: &[(&str, &str, &[&str])],
    ) -> InspectFacts {
        InspectFacts {
            export_records: Some(Fact::Complete {
                value: ExportRecords {
                    objects: roots.iter().map(|root| root.to_string()).collect(),
                    records,
                },
            }),
            export_markers: Some(Fact::Complete {
                value: ExportMarkers {
                    objects: markers
                        .iter()
                        .map(|(object, file, names)| ObjectMarkers {
                            object: object.to_string(),
                            kind: Generated::Native,
                            file: file.to_string(),
                            names: names.iter().map(|name| name.to_string()).collect(),
                        })
                        .collect(),
                },
            }),
            glue_kcfi: Some(Fact::Complete {
                value: GlueKcfi::default(),
            }),
            ..InspectFacts::default()
        }
    }

    /// The facts of [`TWO_OBJECTS`] whose object `arch` exports [`WRITE`]: its record in
    /// the root of `arch` and its marker in the generated unit of `arch`.
    fn arch_writes() -> InspectFacts {
        native_facts(
            &TWO_ROOTS,
            vec![write_record(TWO_ROOTS[0], "u32", "")],
            &[("arch", "arch_exports.gen.o", &["demo_write"])],
        )
    }

    /// `facts` of a gate that passed.
    fn passed(facts: &InspectFacts) -> Option<ExportFacts<'_>> {
        Some(ExportFacts {
            facts,
            failure: None,
        })
    }

    /// A failure of the plugin's gate with the chain `chain`.
    fn gate_failure(chain: &[&str]) -> Failure {
        Failure {
            kind: lunar_plugin_api::FailureKind::Malformed,
            chain: chain.iter().map(|link| link.to_string()).collect(),
        }
    }

    fn two_object_source(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-native-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["arch", "policy", "ffi", ABI_DIR] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("build.toml"), TWO_OBJECTS).unwrap();
        fs::write(dir.join("arch/main.rs"), format!("{ARCH_ROOT}{WRITE}\n")).unwrap();
        fs::write(dir.join("policy/main.rs"), POLICY_ROOT).unwrap();
        fs::write(dir.join("ffi/mod.rs"), "pub(crate) fn helper() {}\n").unwrap();
        fs::write(dir.join("ffi/policy.rs"), "pub(crate) fn helper() {}\n").unwrap();
        fs::write(dir.join(EXPECTED), WRITE_BASELINE).unwrap();
        dir
    }

    /// What generating the exports of staged sources reads besides them: the facts the
    /// plugin read from the vendor files, and the renames of staging.
    struct Staged {
        facts: FeatureFacts,
        renames: Vec<(String, String)>,
    }

    /// Parses `text` and renames the Rust roots in `dir` to their staged names, as
    /// staging does before generation, after the plugin read the facts of the files.
    fn stage(dir: &Path, text: &str) -> (BuildSpec, Staged) {
        let mut spec = BuildSpec::parse(text).unwrap();
        let facts = recorded::of_dir_with(dir, &spec);
        let renames = spec.stage_rust_roots();
        for (from, to) in &renames {
            fs::rename(dir.join(from), dir.join(to)).unwrap();
        }
        (spec, Staged { facts, renames })
    }

    /// Stages the native exports of the feature `tests/demo` staged in `dir` (`staged`),
    /// whose vendor directory is `source`: judged by core, rendered by the recorded
    /// plugin, checked and written.
    fn generate_staged(
        dir: &Path,
        staged: &Staged,
        source: &Path,
        spec: &mut BuildSpec,
        pins: &FeaturePins,
    ) -> Result<()> {
        let src = DirFacts {
            dir,
            facts: &staged.facts,
            renames: &staged.renames,
            patches: true,
        };
        let native = judge_native(&src, source, "tests/demo", spec, pins)?;
        let request = FeatureRequest {
            objects: objects_of(spec),
            native,
            ..FeatureRequest::default()
        };
        render(dir, spec, GenerateMode::Module, request)
    }

    /// Creates the module directories of [`TWO_OBJECTS`] in the object directory `dir`.
    fn module_dirs(dir: &Path) {
        for sub in ["arch", "policy", "ffi"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
    }

    #[test]
    fn native_exports_go_to_the_object_whose_root_declares_them() {
        let dir = two_object_source("generate");
        let (mut spec, staged) = stage(&dir, TWO_OBJECTS);
        generate_staged(&dir, &staged, &dir, &mut spec, &FeaturePins::default()).unwrap();
        // Only the exporting object gets the C definitions and only its root the types.
        assert_eq!(
            spec.object[0].get_ref().sources,
            ["arch/arch_main.rs", "ffi/scmi.c", "arch_exports.gen.c"]
        );
        assert_eq!(spec.object[1].get_ref().sources, ["policy/policy_main.rs"]);
        let c = fs::read_to_string(dir.join("arch_exports.gen.c")).unwrap();
        assert!(c.contains(
            "LUNAR_RUST_EXPORT_GPL(void, demo_write, LUNAR_RUST_PROTO(unsigned int partid), LUNAR_RUST_ARGS(partid));"
        ));
        assert!(!dir.join("lunar_exports.gen.c").exists());
        assert!(!dir.join("policy_exports.gen.c").exists());
        let root = fs::read_to_string(dir.join("arch/arch_main.rs")).unwrap();
        assert!(root.contains("mod __lunar_export_types {\npub(crate) type demo_write = extern \"C\" fn(u32) -> ();\n}"));
        assert_eq!(
            fs::read_to_string(dir.join("policy/policy_main.rs")).unwrap(),
            POLICY_ROOT
        );
        fs::remove_dir_all(&dir).unwrap();

        // Below a root, the owner is ambiguous with several roots.
        let dir = two_object_source("nested");
        fs::write(dir.join("arch/main.rs"), ARCH_ROOT).unwrap();
        fs::write(dir.join("ffi/mod.rs"), WRITE).unwrap();
        let (mut spec, nested) = stage(&dir, TWO_OBJECTS);
        let error =
            generate_staged(&dir, &nested, &dir, &mut spec, &FeaturePins::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("ffi/mod.rs: with several Rust roots"),
            "{error}"
        );
        assert!(!dir.join("arch_exports.gen.c").exists());

        // With one object and one root, any file of the crate declares, as before.
        let one = TWO_OBJECTS
            .split("[[object]]\n        name = \"policy\"")
            .next()
            .unwrap();
        // The roots are already staged in dir.
        let mut spec = BuildSpec::parse(one).unwrap();
        let staged = Staged {
            facts: nested.facts,
            renames: spec.stage_rust_roots(),
        };
        generate_staged(&dir, &staged, &dir, &mut spec, &FeaturePins::default()).unwrap();
        assert_eq!(
            spec.object[0].get_ref().sources,
            ["arch/arch_main.rs", "ffi/scmi.c", "lunar_exports.gen.c"]
        );
        assert!(dir.join("lunar_exports.gen.c").exists());
        assert!(
            fs::read_to_string(dir.join("arch/arch_main.rs"))
                .unwrap()
                .contains("type demo_write")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An `export_var!` block of `entries`.
    fn vars_block(entries: &str) -> String {
        format!("lunar::export_var! {{\n{entries}}}\n")
    }

    const READY: &str = "    READY: i32 {\n        symbol: demo_ready,\n        gpl: true,\n        crc_pin: \"0x0badf00d\",\n        default: -1,\n    },\n";
    const LIMIT: &str = "    LIMIT: usize {\n        symbol: demo_limit,\n    },\n";
    const VAR_ROWS: &str = "0x0badf00d\tdemo_ready\t-\tEXPORT_SYMBOL_GPL\t\n0x7ec472ba\tdemo_limit\t-\tEXPORT_SYMBOL\t\n";

    #[test]
    fn export_var_entries_get_storage_in_the_object_whose_root_reaches_them() {
        let dir = two_object_source("vars");
        fs::write(dir.join("ffi/mod.rs"), vars_block(READY)).unwrap();
        // The object policy has no native function export: it gets a unit for its
        // variable alone.
        fs::write(dir.join("ffi/policy.rs"), vars_block(LIMIT)).unwrap();
        // A file that no root reaches, such as a compile-fail fixture, declares nothing,
        // however wrong it is.
        fs::create_dir_all(dir.join("compile_fail")).unwrap();
        fs::write(
            dir.join("compile_fail/legacy.rs"),
            vars_block(
                "    OLD: i32 {\n        symbol: demo_old,\n        id: demo_storage,\n    },\n",
            ),
        )
        .unwrap();
        fs::write(dir.join(EXPECTED), format!("{WRITE_BASELINE}{VAR_ROWS}")).unwrap();
        // A c-data-export item approves the pinned entry: its CRC, the size of its type
        // and the file that declares it.
        let pins = data_pins("demo_ready", "ffi/mod.rs", 4, "0x0badf00d");
        let facts = recorded::of_dir(&dir);
        assert_eq!(
            declared_crc_pins(&dir, &facts).unwrap(),
            Some(DeclaredPins {
                functions: BTreeMap::new(),
                vars: [
                    ("demo_limit".to_string(), String::new()),
                    ("demo_ready".to_string(), "0x0badf00d".to_string()),
                ]
                .into(),
            })
        );
        let (mut spec, staged) = stage(&dir, TWO_OBJECTS);
        let generate = |spec: &mut BuildSpec, pins: &FeaturePins| {
            generate_staged(&dir, &staged, &dir, spec, pins).map_err(|e| format!("{e:#}"))
        };
        let refused = |pins: &FeaturePins, expected: &str| {
            let error = generate(&mut spec.clone(), pins).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        };
        refused(
            &FeaturePins::default(),
            "demo_ready: crc_pin needs a c-data-export item { crc, size, source = \"ffi/mod.rs\" }",
        );
        refused(
            &data_pins("demo_ready", "ffi/mod.rs", 4, "0x0badf00e"),
            "demo_ready: crc_pin \"0x0badf00d\" differs from the c-data-export entry",
        );
        // An i32 turned into an isize, or a bool, keeps no stock object of 4 bytes.
        refused(
            &data_pins("demo_ready", "ffi/mod.rs", 8, "0x0badf00d"),
            "demo_ready: the c-data-export entry of the vendor's allow/ has size 8, but export_var! type i32 has size 4",
        );
        refused(
            &data_pins("demo_ready", "ffi/policy.rs", 4, "0x0badf00d"),
            "demo_ready: the c-data-export entry of the vendor's allow/ has source \"ffi/policy.rs\", but ffi/mod.rs declares the export_var! entry",
        );
        // A crc-pin entry approves function exports only.
        refused(
            &FeaturePins {
                crc: [("demo_ready".to_string(), "0x0badf00d".to_string())].into(),
                ..pins.clone()
            },
            "demo_ready: the crc-pin entry of the vendor's allow/ names this export_var! entry; crc-pin approves function exports",
        );
        // An unpinned entry has no item, and an item with a Rust source names a pinned
        // entry.
        let mut extra = pins.clone();
        extra
            .c_data
            .extend(data_pins("demo_limit", "ffi/policy.rs", 8, "0x7ec472ba").c_data);
        refused(
            &extra,
            "demo_limit: the c-data-export entry of the vendor's allow/ names this export_var! entry, which has no crc_pin",
        );
        let mut extra = pins.clone();
        extra
            .c_data
            .extend(data_pins("demo_gone", "ffi/mod.rs", 4, "0x7ec472ba").c_data);
        refused(
            &extra,
            "names Rust sources for symbols that no export_var! entry of the feature declares: [\"demo_gone\"]",
        );
        // An item with a C source is no approval of an entry.
        refused(
            &data_pins("demo_ready", "ffi/scmi.c", 4, "0x0badf00d"),
            "demo_ready: the c-data-export entry of the vendor's allow/ has source \"ffi/scmi.c\", but ffi/mod.rs declares",
        );
        generate(&mut spec, &pins).unwrap();
        assert_eq!(
            spec.object[0].get_ref().sources,
            ["arch/arch_main.rs", "ffi/scmi.c", "arch_exports.gen.c"]
        );
        assert_eq!(
            spec.object[1].get_ref().sources,
            ["policy/policy_main.rs", "policy_exports.gen.c"]
        );
        let arch = fs::read_to_string(dir.join("arch_exports.gen.c")).unwrap();
        assert!(
            arch.ends_with(
                "#include <linux/stddef.h>\n#include <linux/types.h>\nLUNAR_RUST_EXPORT_VAR_GPL(int, demo_ready, -1);\nANDROID_KABI_CRC_PIN(demo_ready, 0x0badf00d);\n"
            ),
            "{arch}"
        );
        let policy = fs::read_to_string(dir.join("policy_exports.gen.c")).unwrap();
        assert!(
            policy.ends_with("LUNAR_RUST_EXPORT_VAR(ulong, demo_limit, 0);\n"),
            "{policy}"
        );
        // Variables append no Rust types.
        assert_eq!(
            fs::read_to_string(dir.join("policy/policy_main.rs")).unwrap(),
            POLICY_ROOT
        );
        assert_eq!(
            exporting_objects(&dir, &facts, &spec, &staged.renames).unwrap(),
            ["arch".to_string(), "policy".to_string()].into()
        );
        fs::remove_dir_all(&dir).unwrap();

        // The baseline holds every variable with its kind and namespace.
        let dir = two_object_source("vars-baseline");
        fs::write(dir.join("ffi/policy.rs"), vars_block(LIMIT)).unwrap();
        let (spec, staged) = stage(&dir, TWO_OBJECTS);
        let generate = |rows: &str| {
            fs::write(dir.join(EXPECTED), format!("{WRITE_BASELINE}{rows}")).unwrap();
            generate_staged(
                &dir,
                &staged,
                &dir,
                &mut spec.clone(),
                &FeaturePins::default(),
            )
            .map_err(|e| format!("{e:#}"))
        };
        let error = generate("").unwrap_err();
        assert!(
            error.contains("demo_limit: the committed export baseline has no row"),
            "{error}"
        );
        let error = generate("0x7ec472ba\tdemo_limit\t-\tEXPORT_SYMBOL_GPL\t\n").unwrap_err();
        assert!(
            error.contains("demo_limit: GPL/namespace mismatch"),
            "{error}"
        );
        generate("0x7ec472ba\tdemo_limit\t-\tEXPORT_SYMBOL\t\n").unwrap();
        fs::remove_dir_all(&dir).unwrap();

        // With several roots, a variable in a file that two roots reach has no owner.
        let dir = two_object_source("vars-shared");
        fs::write(
            dir.join("arch/main.rs"),
            format!("{ARCH_ROOT}#[path = \"../ffi/shared.rs\"]\nmod shared;\n{WRITE}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("policy/main.rs"),
            format!("{POLICY_ROOT}#[path = \"../ffi/shared.rs\"]\nmod shared;\n"),
        )
        .unwrap();
        fs::write(dir.join("ffi/shared.rs"), vars_block(LIMIT)).unwrap();
        fs::write(
            dir.join(EXPECTED),
            format!("{WRITE_BASELINE}0x7ec472ba\tdemo_limit\t-\tEXPORT_SYMBOL\t\n"),
        )
        .unwrap();
        let (mut spec, staged) = stage(&dir, TWO_OBJECTS);
        let error =
            generate_staged(&dir, &staged, &dir, &mut spec, &FeaturePins::default()).unwrap_err();
        assert!(
            format!("{error:#}").contains("ffi/shared.rs: lunar::export_var! in a file that several Rust roots reach (arch/main.rs, policy/main.rs)"),
            "{error:#}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pinned_export_var_entry_keeps_the_stock_kind_and_namespace() {
        let var = |gpl: bool, namespace: &str, pin: &str| {
            [(
                "demo_ready".to_string(),
                ExportVar {
                    symbol: "demo_ready".to_string(),
                    rust: "i32".to_string(),
                    c: "int".to_string(),
                    gpl,
                    namespace: namespace.to_string(),
                    pin: pin.to_string(),
                    default: None,
                },
            )]
            .into()
        };
        let baseline = |kind: &str, namespace: &str| {
            expected_exports(&format!(
                "{WRITE_BASELINE}0x0badf00d\tdemo_ready\t-\t{kind}\t{namespace}\n"
            ))
            .unwrap()
        };
        let judged = |vars: &BTreeMap<String, ExportVar>, kind: &str, namespace: &str| {
            without_vars(vars, baseline(kind, namespace)).map_err(|e| format!("{e:#}"))
        };
        let rest = judged(&var(true, "", "0x0badf00d"), "EXPORT_SYMBOL_GPL", "").unwrap();
        assert!(!rest.contains_key("demo_ready") && rest.contains_key("demo_write"));
        // Unpinned, the entry keeps the kind and namespace it declares.
        judged(&var(false, "DEMO", ""), "EXPORT_SYMBOL", "DEMO").unwrap();
        // Pinned, it keeps the stock ABI of an approved C data export: GPL, no namespace.
        for (vars, kind, namespace) in [
            (var(false, "", "0x0badf00d"), "EXPORT_SYMBOL", ""),
            (var(true, "DEMO", "0x0badf00d"), "EXPORT_SYMBOL_GPL", "DEMO"),
        ] {
            let error = judged(&vars, kind, namespace).unwrap_err();
            assert!(
                error.contains("demo_ready: C data baseline differs from the approved stock ABI"),
                "{error}"
            );
        }
        let error = judged(&var(true, "", "0x0badf00e"), "EXPORT_SYMBOL_GPL", "").unwrap_err();
        assert!(
            error.contains("demo_ready: crc_pin 0x0badf00e differs from the committed baseline"),
            "{error}"
        );
    }

    #[test]
    fn export_var_entries_are_checked_in_the_generated_unit_and_the_final_exports() {
        let source = two_object_source("vars-check");
        let limit = "    LIMIT: usize {\n        symbol: demo_limit,\n        gpl: true,\n        crc_pin: \"0x0badf00d\",\n    },\n";
        fs::write(source.join("ffi/policy.rs"), vars_block(limit)).unwrap();
        fs::write(
            source.join(EXPECTED),
            format!("{WRITE_BASELINE}0x0badf00d\tdemo_limit\t-\tEXPORT_SYMBOL_GPL\t\n"),
        )
        .unwrap();
        let dir = source.with_file_name(format!("lunar-native-vars-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        module_dirs(&dir);
        let symvers = dir.join("Module.symvers");
        let good_symvers = "0x12345678\tdemo_write\tarch\tEXPORT_SYMBOL_GPL\t\n0x0badf00d\tdemo_limit\tpolicy\tEXPORT_SYMBOL_GPL\t\n";
        let rule: &[u8] = b"1\0crc_pin\0demo_limit\x000x0badf00d\0";
        let good = [("demo_limit", 8), ("__export_symbol_demo_limit", 0)];
        let pins = data_pins("demo_limit", "ffi/policy.rs", 8, "0x0badf00d");
        let facts = |limit: &[&str]| {
            native_facts(
                &TWO_ROOTS,
                vec![write_record(TWO_ROOTS[0], "u32", "")],
                &[
                    ("arch", "arch_exports.gen.o", &["demo_write"]),
                    ("policy", "policy_exports.gen.o", limit),
                ],
            )
        };
        let run = |data: &[(&str, u64)],
                   rules: &[u8],
                   text: &str,
                   pins: &FeaturePins,
                   inspect: &InspectFacts| {
            fs::write(dir.join("policy_exports.gen.o"), kabi_object(data, rules)).unwrap();
            fs::write(&symvers, text).unwrap();
            check(
                &dir,
                &source,
                &recorded::of_dir(&source),
                &symvers,
                "tests/demo",
                FeatureMode::Module,
                None,
                pins,
                &PinScope::default(),
                passed(inspect),
            )
            .map(|passed| passed.exports)
            .map_err(|e| format!("{e:#}"))
        };
        let all = facts(&["demo_limit"]);
        assert_eq!(run(&good, rule, good_symvers, &pins, &all).unwrap(), 2);
        let fails = |result: Result<usize, String>, expected: &str| {
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        };
        // The CRC pin gate refuses the rule of the generated unit without the entry.
        fails(
            run(&good, rule, good_symvers, &FeaturePins::default(), &all),
            "demo_limit: policy_exports.gen.o pins its CRC to 0x0badf00d with a crc_pin kABI rule that abi/crc-pins.txt does not list",
        );
        fails(
            run(
                &[("demo_limit", 4), ("__export_symbol_demo_limit", 0)],
                rule,
                good_symvers,
                &pins,
                &all,
            ),
            "demo_limit: C data definition must have the approved size and ELF kind",
        );
        fails(
            run(&[("demo_limit", 8)], rule, good_symvers, &pins, &all),
            "demo_limit: missing C data export marker",
        );
        fails(
            run(&good, b"", good_symvers, &pins, &all),
            "demo_limit: policy_exports.gen.o has the crc_pin kABI rules [], but export_var! declares [\"0x0badf00d\"]",
        );
        fails(
            run(
                &good,
                rule,
                &good_symvers.replace("0x0badf00d", "0x0badf00e"),
                &pins,
                &all,
            ),
            "demo_limit: final C data CRC/GPL/namespace mismatch",
        );
        fails(
            run(
                &good,
                rule,
                &good_symvers.replace("demo_limit\tpolicy", "demo_limit\tarch"),
                &pins,
                &all,
            ),
            "demo_limit: final export provider arch is not policy",
        );
        fails(
            run(&good, rule, good_symvers, &pins, &facts(&[])),
            "native export marker coverage differs",
        );
        // Variables write no export record: one would be a record without a declaration.
        let mut recorded = facts(&["demo_limit"]);
        if let Some(Fact::Complete { value }) = &mut recorded.export_records {
            let mut record = write_record(TWO_ROOTS[1], "u32", "");
            record.name = "demo_limit".to_string();
            value.records.push(record);
        }
        fails(
            run(&good, rule, good_symvers, &pins, &recorded),
            "records differ",
        );
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn native_exports_of_a_single_file_object_fail_before_kbuild() {
        // The generated C file makes the single-file object policy composite, and its
        // Rust leaf policy.o would then be a member of policy.o. The vendor check
        // rejects a Rust root not named main.rs (E-LAYOUT); Kbuild rendering still
        // refuses the collision on its own.
        let dir = two_object_source("single-file");
        fs::write(dir.join("arch/main.rs"), ARCH_ROOT).unwrap();
        fs::write(dir.join("policy.rs"), format!("{WRITE}\n")).unwrap();
        let mut v2 = V2Feature {
            id: "tests/demo".into(),
            manifest: crate::build::manifest::Manifest::parse(
                "name = \"Demo\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[preset]\nenable = \"m\"\n",
            )
            .unwrap(),
            options: crate::build::manifest::Options::parse(
                "tests/demo",
                "[enable]\ntype = \"tristate\"\n",
            )
            .unwrap(),
            build: BuildSpec::parse(&TWO_OBJECTS.replace("policy/main.rs", "policy.rs")).unwrap(),
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Default::default(),
        };
        let kbuild = v2.kbuild().unwrap();
        assert!(
            kbuild.contains(" += policy.o\n") && !kbuild.contains("policy-y"),
            "{kbuild}"
        );
        v2.facts = std::sync::Arc::new(recorded::of_dir_with(&dir, &v2.build));
        stage_generated(&dir, &dir, &mut v2, &FeaturePins::default(), &[]).unwrap();
        assert_eq!(
            v2.build.object[1].get_ref().sources,
            ["policy.rs", "policy_exports.gen.c"]
        );
        for error in [v2.kbuild().unwrap_err(), v2.module_kbuild("").unwrap_err()] {
            assert!(
                error.contains("composite object policy must not contain policy.rs"),
                "{error}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn native_export_records_and_markers_are_checked_per_object() {
        let source = two_object_source("check-source");
        let dir = source.with_file_name(format!("lunar-native-check-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        module_dirs(&dir);
        let symvers = dir.join("Module.symvers");
        let provide = |providers: &[&str]| {
            let lines = providers.iter().map(|provider| {
                format!("0x12345678\tdemo_write\t{provider}\tEXPORT_SYMBOL_GPL\t\n")
            });
            fs::write(&symvers, lines.collect::<String>()).unwrap();
        };
        provide(&["arch"]);
        let check_with = |mode, inspected: Option<ExportFacts<'_>>| {
            check(
                &dir,
                &source,
                &recorded::of_dir(&source),
                &symvers,
                "tests/demo",
                mode,
                None,
                &FeaturePins::default(),
                &PinScope::default(),
                inspected,
            )
            .map(|passed| passed.exports)
        };
        let check_as = |mode, facts: &InspectFacts| check_with(mode, passed(facts));
        let check = |facts: &InspectFacts| check_as(FeatureMode::Module, facts);
        let fails = |facts: &InspectFacts, expected: &str| {
            let error = format!("{:#}", check(facts).unwrap_err());
            assert!(error.contains(expected), "{expected}: {error}");
        };
        // The objects of the roots carry their staged names.
        assert_eq!(check(&arch_writes()).unwrap(), 1);
        // A stale record with the same name, kind, namespace and pin but another signature
        // fails: the record carries the signature that the macro saw. So does one whose
        // pin differs, and a feature handed to no plugin, which has no records.
        let record = |param: &str, pin: &str| {
            native_facts(
                &TWO_ROOTS,
                vec![write_record(TWO_ROOTS[0], param, pin)],
                &[("arch", "arch_exports.gen.o", &["demo_write"])],
            )
        };
        fails(&record("u64", ""), "records differ");
        fails(&record("u32", "0x12345678"), "records differ");
        // So does one whose kind or namespace is not that of the declaration.
        let mut unlicensed = write_record(TWO_ROOTS[0], "u32", "");
        unlicensed.gpl = false;
        let mut spaced = write_record(TWO_ROOTS[0], "u32", "");
        spaced.namespace = "DEMO".to_string();
        for changed in [unlicensed, spaced] {
            fails(
                &native_facts(
                    &TWO_ROOTS,
                    vec![changed],
                    &[("arch", "arch_exports.gen.o", &["demo_write"])],
                ),
                "records differ",
            );
        }
        // The plugin lists the declaring root's object but no record of it.
        fails(
            &native_facts(
                &TWO_ROOTS,
                Vec::new(),
                &[("arch", "arch_exports.gen.o", &["demo_write"])],
            ),
            "records differ",
        );
        // The symbol versions are the kernel's Module.symvers here (the
        // build's fallback without vmlinux.symvers): a CRC that differs
        // from the baseline fails.
        fs::write(
            &symvers,
            "0x12345679\tdemo_write\tarch\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        fails(
            &arch_writes(),
            "demo_write: export CRC mismatch: expected 0x12345678, actual 0x12345679",
        );
        provide(&["arch"]);
        let error = check_with(FeatureMode::Module, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("records differ"), "{error}");
        // A record twice in one object, or in two roots, fails.
        let twice = |second: &str| {
            native_facts(
                &TWO_ROOTS,
                vec![
                    write_record(TWO_ROOTS[0], "u32", ""),
                    write_record(second, "u32", ""),
                ],
                &[("arch", "arch_exports.gen.o", &["demo_write"])],
            )
        };
        fails(&twice(TWO_ROOTS[0]), "duplicate or renamed export record");
        fails(
            &twice(TWO_ROOTS[1]),
            "duplicate export records across roots",
        );
        // The final record comes once from the module of the exporting object, whatever
        // path modpost gives it, or from vmlinux when the feature is built in.
        provide(&["/out/tests/demo/arch"]);
        assert_eq!(check(&arch_writes()).unwrap(), 1);
        provide(&["vmlinux"]);
        assert_eq!(check_as(FeatureMode::Builtin, &arch_writes()).unwrap(), 1);
        for (provider, mode) in [
            ("policy", FeatureMode::Module),
            ("vmlinux", FeatureMode::Module),
        ] {
            provide(&[provider]);
            let error = check_as(mode, &arch_writes()).unwrap_err().to_string();
            assert!(
                error.contains(&format!(
                    "demo_write: final export provider {provider} is not"
                )),
                "{error}"
            );
        }
        // Built in, the baseline row must come from vmlinux.
        provide(&["arch"]);
        let error = check_as(FeatureMode::Builtin, &arch_writes())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("lists demo_write, which vmlinux does not export"),
            "{error}"
        );
        provide(&["arch", "arch"]);
        fails(&arch_writes(), "must hold one record");
        provide(&["arch"]);
        // The record of a declaration must come from the root that declares it.
        fails(
            &native_facts(
                &TWO_ROOTS,
                vec![write_record(TWO_ROOTS[1], "u32", "")],
                &[("arch", "arch_exports.gen.o", &["demo_write"])],
            ),
            "demo_write: export record is in policy/main.rs, not in the Rust root arch/main.rs",
        );
        // The marker must come from the generated unit of the exporting object, whose
        // markers the plugin reports: in the unit of another object, none, or a marker
        // of no export besides it fails.
        for markers in [
            &[
                ("arch", "arch_exports.gen.o", &[][..]),
                ("policy", "policy_exports.gen.o", &["demo_write"][..]),
            ][..],
            &[("arch", "arch_exports.gen.o", &[][..])][..],
            &[("arch", "arch_exports.gen.o", &["demo_write", "extra"][..])][..],
        ] {
            fails(
                &native_facts(
                    &TWO_ROOTS,
                    vec![write_record(TWO_ROOTS[0], "u32", "")],
                    markers,
                ),
                "native export marker coverage differs",
            );
        }
        // The markers of an object with a second generated member (the trace unit) are
        // those of both entries joined: they may be split between them, and a marker of
        // no export in either fails.
        let traced = |exports: &[&str], trace: &[&str]| {
            native_facts(
                &TWO_ROOTS,
                vec![write_record(TWO_ROOTS[0], "u32", "")],
                &[
                    ("arch", "arch_exports.gen.o", exports),
                    ("arch", "lunar_traces.gen.o", trace),
                ],
            )
        };
        assert_eq!(check(&traced(&["demo_write"], &[])).unwrap(), 1);
        assert_eq!(check(&traced(&[], &["demo_write"])).unwrap(), 1);
        fails(
            &traced(&["demo_write"], &["extra"]),
            "native export marker coverage differs",
        );
        fails(
            &traced(&["demo_write", "extra"], &[]),
            "native export marker coverage differs",
        );
        // The plugin's gate failed, or a fact is unreadable: the build stops at the
        // feature with the chain, whatever else agrees.
        let facts = arch_writes();
        let failure = gate_failure(&["export record demo_write", "invalid export record"]);
        let error = check_with(
            FeatureMode::Module,
            Some(ExportFacts {
                facts: &facts,
                failure: Some(&failure),
            }),
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "export record demo_write: invalid export record"
        );
        assert_eq!(
            crate::infra::error::error_report(&error).at.as_deref(),
            Some("tests/demo")
        );
        let unread = InspectFacts {
            export_records: Some(Fact::Unreadable {
                chain: vec!["cannot read arch/arch_main.o".to_string()],
            }),
            ..arch_writes()
        };
        let error = check(&unread).unwrap_err();
        assert_eq!(format!("{error:#}"), "cannot read arch/arch_main.o");
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn every_baseline_row_must_still_be_exported_after_the_build() {
        // The export is gone from the Rust root; the baseline still lists it.
        let source = two_object_source("last");
        fs::write(source.join("arch/main.rs"), ARCH_ROOT).unwrap();
        let dir = source.with_file_name(format!("lunar-native-last-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        module_dirs(&dir);
        fs::write(dir.join("arch/arch_main.o"), test_object(&[])).unwrap();
        fs::write(dir.join("policy/policy_main.o"), test_object(&[])).unwrap();
        let symvers = dir.join("Module.symvers");
        fs::write(&symvers, "").unwrap();
        let check = |spec_source: &Path| {
            check(
                &dir,
                spec_source,
                &recorded::of_dir(spec_source),
                &symvers,
                "tests/demo",
                FeatureMode::Module,
                Some("android14-6.1"),
                &FeaturePins::default(),
                &PinScope::default(),
                None,
            )
            .map(|passed| passed.exports)
        };
        let error = check(&source).unwrap_err().to_string();
        assert!(
            error.contains("lists demo_write, which the build does not export"),
            "{error}"
        );
        // A baseline of comments only, indented or not, or none, lists nothing.
        fs::write(source.join(EXPECTED), "# No exports.\n  # None at all.\n\n").unwrap();
        assert_eq!(check(&source).unwrap(), 0);
        // The baseline of the kernel source replaces the default one.
        fs::write(
            source.join("abi/expected-exports.android14-6.1.symvers"),
            WRITE_BASELINE,
        )
        .unwrap();
        assert!(check(&source).is_err());
        fs::remove_file(source.join("abi/expected-exports.android14-6.1.symvers")).unwrap();
        fs::remove_file(source.join(EXPECTED)).unwrap();
        assert_eq!(check(&source).unwrap(), 0);
        // Without an export to judge, the plugin's gate that failed still stops the build.
        let facts = native_facts(&TWO_ROOTS, Vec::new(), &[]);
        let failure = gate_failure(&["cannot read arch/arch_main.o"]);
        let error = super::check(
            &dir,
            &source,
            &recorded::of_dir(&source),
            &symvers,
            "tests/demo",
            FeatureMode::Module,
            Some("android14-6.1"),
            &FeaturePins::default(),
            &PinScope::default(),
            Some(ExportFacts {
                facts: &facts,
                failure: Some(&failure),
            }),
        )
        .unwrap_err();
        assert_eq!(format!("{error:#}"), "cannot read arch/arch_main.o");

        // Rows around a blank line and an indented comment; a built-in feature exports
        // from vmlinux, not from a module of the tree.
        let rows = "0x12345678\tdemo_write\t-\tEXPORT_SYMBOL_GPL\t\n\n  # Flags.\n0x23456789\tdemo_flag\t-\tEXPORT_SYMBOL_GPL\t\n";
        fs::write(source.join(EXPECTED), rows).unwrap();
        fs::write(
            &symvers,
            "0x12345678\tdemo_write\tvmlinux\tEXPORT_SYMBOL_GPL\t\n0x23456789\tdemo_flag\tvmlinux\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        let symvers_text = || Ok(fs::read_to_string(&symvers)?);
        check_baseline_exported(&source, None, FeatureMode::Builtin, symvers_text).unwrap();
        fs::write(
            &symvers,
            "0x12345678\tdemo_write\tvmlinux\tEXPORT_SYMBOL_GPL\t\n0x23456789\tdemo_flag\tdrivers/x\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        let error = check_baseline_exported(&source, None, FeatureMode::Builtin, symvers_text)
            .unwrap_err()
            .to_string();
        assert!(error.contains("lists demo_flag,"), "{error}");
        // A module's exports do not cover a row the kernel image owns.
        fs::write(
            source.join(EXPECTED),
            "0x23456789\tdemo_flag\tvmlinux\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        fs::write(&symvers, "").unwrap();
        check_baseline_exported(&source, None, FeatureMode::Module, symvers_text).unwrap();
        fs::remove_file(source.join(EXPECTED)).unwrap();

        // The Rust root replaced by C code: a C export the build makes stays listed, the
        // old Rust export does not.
        fs::remove_dir_all(source.join("arch")).unwrap();
        fs::remove_dir_all(source.join("policy")).unwrap();
        fs::write(
            source.join("build.toml"),
            "[[object]]\nname = \"demo\"\nsources = [\"demo.c\"]\nwhen = \"enable\"\n",
        )
        .unwrap();
        fs::write(source.join("demo.c"), "EXPORT_SYMBOL_GPL(demo_read);\n").unwrap();
        let both = format!("{WRITE_BASELINE}0x23456789\tdemo_read\t-\tEXPORT_SYMBOL_GPL\t\n");
        fs::write(source.join(EXPECTED), &both).unwrap();
        fs::write(
            &symvers,
            "0x23456789\tdemo_read\tdemo\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        let error = check(&source).unwrap_err().to_string();
        assert!(
            error.contains("lists demo_write, which the build does not export"),
            "{error}"
        );
        fs::write(
            source.join(EXPECTED),
            "0x23456789\tdemo_read\t-\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        assert_eq!(check(&source).unwrap(), 0);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn native_exports_of_the_second_object_are_generated_and_checked_there() {
        // Only the second object exports, so taking the first object or root fails.
        let source = two_object_source("second");
        fs::write(source.join("arch/main.rs"), ARCH_ROOT).unwrap();
        fs::write(
            source.join("policy/main.rs"),
            format!("{POLICY_ROOT}{WRITE}\n"),
        )
        .unwrap();
        let dir = source.with_file_name(format!("lunar-native-second-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        module_dirs(&dir);
        let symvers = dir.join("Module.symvers");
        // The record in the root `record` (an index of the roots), the marker in the unit
        // of `marker`, each unit of the two objects reported.
        let facts = |record: usize, marker: &str| {
            let names = |object: &str| -> &'static [&'static str] {
                if object == marker {
                    &["demo_write"]
                } else {
                    &[]
                }
            };
            native_facts(
                &TWO_ROOTS,
                vec![write_record(TWO_ROOTS[record], "u32", "")],
                &[
                    ("arch", "arch_exports.gen.o", names("arch")),
                    ("policy", "policy_exports.gen.o", names("policy")),
                ],
            )
        };
        let check = |provider: &str, facts: &InspectFacts| {
            fs::write(
                &symvers,
                format!("0x12345678\tdemo_write\t{provider}\tEXPORT_SYMBOL_GPL\t\n"),
            )
            .unwrap();
            check(
                &dir,
                &source,
                &recorded::of_dir(&source),
                &symvers,
                "tests/demo",
                FeatureMode::Module,
                None,
                &FeaturePins::default(),
                &PinScope::default(),
                passed(facts),
            )
            .map(|passed| passed.exports)
        };
        assert_eq!(check("policy", &facts(1, "policy")).unwrap(), 1);
        let fails = |provider: &str, facts: &InspectFacts, expected: &str| {
            let error = check(provider, facts).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        };
        // The final record from the first module, the record in the first root and the
        // marker in the first leaf each fail.
        fails(
            "arch",
            &facts(1, "policy"),
            "final export provider arch is not policy",
        );
        fails(
            "policy",
            &facts(0, "policy"),
            "export record is in arch/main.rs, not in the Rust root policy/main.rs",
        );
        fails(
            "policy",
            &facts(1, "arch"),
            "native export marker coverage differs",
        );
        fs::remove_dir_all(&dir).unwrap();

        // Generation writes the C file of the second object and the types of its root.
        let (mut spec, staged) = stage(&source, TWO_OBJECTS);
        generate_staged(
            &source,
            &staged,
            &source,
            &mut spec,
            &FeaturePins::default(),
        )
        .unwrap();
        assert_eq!(
            spec.object[0].get_ref().sources,
            ["arch/arch_main.rs", "ffi/scmi.c"]
        );
        assert_eq!(
            spec.object[1].get_ref().sources,
            ["policy/policy_main.rs", "policy_exports.gen.c"]
        );
        assert!(source.join("policy_exports.gen.c").exists());
        assert!(!source.join("arch_exports.gen.c").exists());
        assert!(
            fs::read_to_string(source.join("policy/policy_main.rs"))
                .unwrap()
                .contains("type demo_write")
        );
        assert_eq!(
            fs::read_to_string(source.join("arch/arch_main.rs")).unwrap(),
            ARCH_ROOT
        );
        fs::remove_dir_all(&source).unwrap();
    }

    // Guard: the plugin gets the objects with native exports, the members that generate
    // added to each object, and the glue and the prefixed parameters of a glue object, as
    // the export gate computes them.
    #[test]
    fn the_inspect_context_names_the_exporting_objects_and_the_glue_parameters() {
        let source = two_object_source("context");
        let added = crate::build::generate::Members::from([(
            "arch".to_string(),
            vec![
                "arch_exports.gen.c".to_string(),
                "lunar_traces.gen.c".to_string(),
            ],
        )]);
        let build =
            crate::build::inspect::build_of(&source, &recorded::of_dir(&source), &added).unwrap();
        let generated: Vec<(&str, &[String])> = build
            .objects
            .iter()
            .map(|o| (o.name.as_str(), o.generated.as_slice()))
            .collect();
        assert_eq!(
            generated,
            [("arch", &added["arch"][..]), ("policy", &[][..]),]
        );
        let objects: Vec<(&str, &[String], bool, bool)> = build
            .objects
            .iter()
            .map(|o| (o.name.as_str(), o.sources.as_slice(), o.exports, o.glue))
            .collect();
        assert_eq!(
            objects,
            [
                (
                    "arch",
                    &["arch/arch_main.rs".to_string(), "ffi/scmi.c".to_string()][..],
                    true,
                    false
                ),
                (
                    "policy",
                    &["policy/policy_main.rs".to_string()][..],
                    false,
                    false
                ),
            ]
        );
        assert!(
            build
                .objects
                .iter()
                .all(|o| o.derived_glue.is_none() && o.params.is_empty())
        );
        fs::remove_dir_all(&source).unwrap();

        let dir = std::env::temp_dir().join(format!("lunar-glue-context-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::create_dir_all(dir.join(ABI_DIR)).unwrap();
        write_mixed_glue(&dir);
        fs::write(dir.join("build.toml"), MIXED_GLUE).unwrap();
        let build = crate::build::inspect::build_of(
            &dir,
            &recorded::of_dir(&dir),
            &crate::build::generate::Members::new(),
        )
        .unwrap();
        let [mixed] = build.objects.as_slice() else {
            panic!("one object: {build:?}");
        };
        assert!(mixed.glue && !mixed.exports);
        assert!(
            mixed
                .derived_glue
                .as_ref()
                .is_some_and(|glue| !glue.entries.is_empty())
        );
        let params: Vec<(&str, Option<&str>)> = mixed
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.prefix.as_deref()))
            .collect();
        assert_eq!(params, [("limit", Some("mixed"))]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The C source that defines the C data export `demo_flag` of [`TWO_OBJECTS`].
    const FLAG: &str = "LUNAR_RUST_EXPORT_VAR_GPL(int, demo_flag, 0);\n";

    #[test]
    fn c_data_exports_come_from_the_c_sources_and_leave_the_function_baseline() {
        let dir = std::env::temp_dir().join(format!("lunar-c-data-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ffi")).unwrap();
        fs::write(dir.join("ffi/scmi.c"), FLAG).unwrap();
        let spec = BuildSpec::parse(TWO_OBJECTS).unwrap();
        let flag = CData {
            name: "demo_flag".into(),
            source: "ffi/scmi.c".into(),
            size: 4,
            stock_crc: None,
        };
        let c_data = |spec: &BuildSpec, pins: &FeaturePins, native: bool| {
            let facts = recorded::of_dir_with(&dir, spec);
            let src = DirFacts {
                dir: &dir,
                facts: &facts,
                renames: &[],
                patches: true,
            };
            c_data(&src, spec, pins, native)
        };
        assert_eq!(
            c_data(&spec, &FeaturePins::default(), true).unwrap(),
            std::slice::from_ref(&flag)
        );
        // Only a feature with native exports reads its C data from the sources.
        assert!(
            c_data(&spec, &FeaturePins::default(), false)
                .unwrap()
                .is_empty()
        );
        // An entry that the vendor approves takes the place of the definition.
        let approved = data_pins("demo_flag", "ffi/scmi.c", 4, "0x1a2b3c4d");
        let data = c_data(&spec, &approved, true).unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].stock_crc.as_deref(), Some("0x1a2b3c4d"));
        // A type outside the sealed set fails; so does a name defined twice.
        fs::write(
            dir.join("ffi/scmi.c"),
            "LUNAR_RUST_EXPORT_VAR(u16, odd, 0);\n",
        )
        .unwrap();
        assert!(c_data(&spec, &FeaturePins::default(), true).is_err());
        fs::write(dir.join("ffi/scmi.c"), format!("{FLAG}{FLAG}")).unwrap();
        assert!(c_data(&spec, &FeaturePins::default(), true).is_err());
        // The baseline keeps the C data CRC as committed, without a stock constant.
        let baseline = expected_exports(&format!(
            "{WRITE_BASELINE}0x0badf00d\tdemo_flag\t-\tEXPORT_SYMBOL\t\n"
        ))
        .unwrap();
        let native = native_baseline("tests/demo", std::slice::from_ref(&flag), &baseline).unwrap();
        assert_eq!(native.keys().collect::<Vec<_>>(), ["demo_write"]);
        let without = expected_exports(WRITE_BASELINE).unwrap();
        assert!(native_baseline("tests/demo", &[flag], &without).is_err());
        assert_eq!(
            approved_baseline("tests/demo", &baseline, &FeaturePins::default())
                .unwrap()
                .len(),
            2
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn c_data_exports_are_checked_in_the_golden_and_the_objects() {
        let source = two_object_source("data-source");
        fs::write(source.join("ffi/scmi.c"), FLAG).unwrap();
        let both = format!("{WRITE_BASELINE}0x0badf00d\tdemo_flag\t-\tEXPORT_SYMBOL_GPL\t\n");
        fs::write(source.join(EXPECTED), &both).unwrap();
        let staged =
            source.with_file_name(format!("lunar-native-data-staged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staged);
        module_dirs(&staged);
        // The baseline under abi/ is read from the source, not staged.
        for file in [
            "arch/main.rs",
            "policy/main.rs",
            "ffi/mod.rs",
            "ffi/policy.rs",
            "ffi/scmi.c",
        ] {
            fs::copy(source.join(file), staged.join(file)).unwrap();
        }
        let (mut spec, facts) = stage(&staged, TWO_OBJECTS);
        assert!(
            generate_staged(&staged, &facts, &staged, &mut spec, &FeaturePins::default()).is_err()
        );
        // Generation holds the vendor's entries against the declarations too.
        let error = generate_staged(
            &staged,
            &facts,
            &source,
            &mut spec,
            &crc_pins(&[("demo_write", "0x12345678")]),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "demo_write: crc_pin \"\" differs from the crc-pin entry of the vendor's allow/"
            ),
            "{error:#}"
        );
        generate_staged(&staged, &facts, &source, &mut spec, &FeaturePins::default()).unwrap();
        fs::remove_dir_all(&staged).unwrap();

        let dir = source.with_file_name(format!("lunar-native-data-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        module_dirs(&dir);
        let facts = arch_writes();
        let symvers = dir.join("Module.symvers");
        let final_symvers = "0x12345678\tdemo_write\tarch\tEXPORT_SYMBOL_GPL\t\n0x0badf00d\tdemo_flag\tarch\tEXPORT_SYMBOL_GPL\t\n";
        let run = |data: &[(&str, u64)], symvers_text: &str| {
            fs::write(dir.join("ffi/scmi.o"), test_object(data)).unwrap();
            fs::write(&symvers, symvers_text).unwrap();
            check(
                &dir,
                &source,
                &recorded::of_dir(&source),
                &symvers,
                "tests/demo",
                FeatureMode::Module,
                None,
                &FeaturePins::default(),
                &PinScope::default(),
                passed(&facts),
            )
            .map(|passed| passed.exports)
        };
        let good = [("demo_flag", 4), ("__export_symbol_demo_flag", 0)];
        fs::write(source.join("ffi/scmi.c"), FLAG).unwrap();
        assert_eq!(run(&good, final_symvers).unwrap(), 2);
        // The gate holds the vendor's entries against the declarations itself.
        let error = check(
            &dir,
            &source,
            &recorded::of_dir(&source),
            &symvers,
            "tests/demo",
            FeatureMode::Module,
            None,
            &crc_pins(&[("demo_write", "0x12345678")]),
            &PinScope::default(),
            passed(&facts),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "demo_write: crc_pin \"\" differs from the crc-pin entry of the vendor's allow/"
            ),
            "{error:#}"
        );
        // A stock CRC that the C source pins needs the vendor's approval.
        fs::write(
            source.join("ffi/scmi.c"),
            format!("{FLAG}ANDROID_KABI_CRC_PIN(demo_flag, 0x0badf00d);\n"),
        )
        .unwrap();
        let error = run(&good, final_symvers).unwrap_err().to_string();
        assert!(
            error.contains("demo_flag: ffi/scmi.c pins its CRC with ANDROID_KABI_CRC_PIN"),
            "{error}"
        );
        // So does a pin in a header of the feature that the source includes.
        fs::write(
            source.join("ffi/scmi.c"),
            format!("#include \"scmi_pin.h\"\n{FLAG}"),
        )
        .unwrap();
        fs::write(
            source.join("ffi/scmi_pin.h"),
            "ANDROID_KABI_CRC_PIN(demo_flag, 0x0badf00d);\n",
        )
        .unwrap();
        let error = run(&good, final_symvers).unwrap_err().to_string();
        assert!(
            error.contains("demo_flag: ffi/scmi_pin.h pins its CRC with ANDROID_KABI_CRC_PIN"),
            "{error}"
        );
        fs::remove_file(source.join("ffi/scmi_pin.h")).unwrap();
        fs::write(source.join("ffi/scmi.c"), FLAG).unwrap();
        // And the compiled object decides whatever the sources spell: a crc_pin rule for
        // the export (here after a byte_size rule) needs the approval, one for another
        // symbol does not, and a section gendwarfksyms would refuse fails. The golden
        // lists both rules, so that the gate of the feature's own pins passes.
        fs::write(
            source.join(crate::kmi::crc_pins::FILE),
            format!(
                "# {}\n0x0badf00d\tdemo_flag\t2026-12-04\n0x0badf00d\tother\t2026-12-04\n",
                crate::kmi::crc_pins::MARKER
            ),
        )
        .unwrap();
        let ruled = |rules: &[u8]| {
            fs::write(dir.join("ffi/scmi.o"), kabi_object(&good, rules)).unwrap();
            fs::write(&symvers, final_symvers).unwrap();
            check(
                &dir,
                &source,
                &recorded::of_dir(&source),
                &symvers,
                "tests/demo",
                FeatureMode::Module,
                None,
                &FeaturePins::default(),
                &PinScope::default(),
                passed(&facts),
            )
            .map(|passed| passed.exports)
        };
        let error =
            ruled(b"1\0byte_size\0struct demo\x0016\x001\0crc_pin\0demo_flag\x000x0badf00d\0")
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("demo_flag: ffi/scmi.o pins its CRC with a crc_pin kABI rule"),
            "{error}"
        );
        assert_eq!(ruled(b"1\0crc_pin\0other\x000x0badf00d\0").unwrap(), 2);
        assert!(ruled(b"1\0crc_pin\0demo_flag\0").is_err());
        fs::remove_file(source.join(crate::kmi::crc_pins::FILE)).unwrap();
        assert!(
            run(
                &[("demo_flag", 8), ("__export_symbol_demo_flag", 0)],
                final_symvers
            )
            .is_err()
        );
        assert!(run(&[("demo_flag", 4)], final_symvers).is_err());
        assert!(run(&good, &final_symvers.replace("0x0badf00d", "0x0badf00e")).is_err());
        // The data comes from the module of the object whose source defines it.
        let error = run(
            &good,
            &final_symvers.replace("demo_flag\tarch", "demo_flag\tpolicy"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("demo_flag: final export provider policy is not arch"),
            "{error}"
        );
        // C data of the feature's second object is held against the module of
        // that object: its size and marker as for the first.
        let second = TWO_OBJECTS
            .replace("[\"arch/main.rs\", \"ffi/scmi.c\"]", "[\"arch/main.rs\"]")
            .replace(
                "[\"policy/main.rs\"]",
                "[\"policy/main.rs\", \"ffi/scmi.c\"]",
            );
        fs::write(source.join("build.toml"), &second).unwrap();
        let policy = final_symvers.replace("demo_flag\tarch", "demo_flag\tpolicy");
        assert_eq!(run(&good, &policy).unwrap(), 2);
        let error = run(
            &[("demo_flag", 8), ("__export_symbol_demo_flag", 0)],
            &policy,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("demo_flag: C data definition must have the approved size and ELF kind"),
            "{error}"
        );
        let error = run(&[("demo_flag", 4)], &policy).unwrap_err().to_string();
        assert!(
            error.contains("demo_flag: missing C data export marker"),
            "{error}"
        );
        let error = run(&good, final_symvers).unwrap_err().to_string();
        assert!(
            error.contains("demo_flag: final export provider arch is not policy"),
            "{error}"
        );
        fs::write(source.join("build.toml"), TWO_OBJECTS).unwrap();
        // Without the definition the data is an undeclared baseline entry.
        fs::write(source.join("ffi/scmi.c"), "int demo_flag;\n").unwrap();
        assert!(run(&good, final_symvers).is_err());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn changed_pin_value_and_unapproved_pin_fail_even_if_all_records_agree() {
        let name = "demo_monitor";
        let pinned = |pin: &str| BTreeMap::from([(name.to_string(), pin.to_string())]);
        let pins = crc_pins(&[(name, "0x5927548d")]);
        // The declaration must carry exactly the value the vendor approves for the feature.
        approve_pins(&pinned("0x5927548d"), &pins).unwrap();
        for (declared, approved) in [
            ("0x5927548c", &pins),
            ("", &pins),
            ("0x5927548d", &FeaturePins::default()),
            // An entry for another symbol of the same vendor does not approve this one.
            ("0x5927548d", &crc_pins(&[("demo_other", "0x5927548d")])),
        ] {
            assert!(
                approve_pins(&pinned(declared), approved).is_err(),
                "{declared:?} {approved:?}"
            );
        }
        // An entry naming a symbol the feature does not export fails too.
        let stray = crc_pins(&[(name, "0x5927548d"), ("demo_gone", "0x00000001")]);
        let error = approve_pins(&pinned("0x5927548d"), &stray)
            .unwrap_err()
            .to_string();
        assert!(error.contains("demo_gone"), "{error}");
        assert!(approve_pins(&BTreeMap::new(), &pins).is_err());
        // The committed baseline and the final symbol versions must keep the approved CRC.
        let declarations = BTreeMap::from([(
            name.to_string(),
            derived_export(
                &format!("#[lunar::export(crc_pin = \"0x5927548d\")] fn {name}() -> i32 {{ 0 }}"),
                "",
            )
            .unwrap(),
        )]);
        let baseline =
            expected_exports(&format!("0x5927548d\t{name}\t-\tEXPORT_SYMBOL\t\n")).unwrap();
        assert!(
            check_symvers(
                &declarations,
                &baseline,
                &format!("0x5927548d\t{name}\tm\tEXPORT_SYMBOL\t\n"),
                &pins
            )
            .is_ok()
        );
        assert!(
            check_symvers(
                &declarations,
                &baseline,
                &format!("0x5927548c\t{name}\tm\tEXPORT_SYMBOL\t\n"),
                &pins
            )
            .is_err()
        );
        let changed =
            expected_exports(&format!("0x5927548c\t{name}\t-\tEXPORT_SYMBOL\t\n")).unwrap();
        assert!(
            check_symvers(
                &declarations,
                &changed,
                &format!("0x5927548c\t{name}\tm\tEXPORT_SYMBOL\t\n"),
                &pins
            )
            .is_err()
        );
    }

    #[test]
    fn every_object_below_the_staged_directory_is_held_against_the_allowed_pins() {
        let base = std::env::temp_dir().join(format!("lunar-own-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (source, out) = (base.join("src"), base.join("out"));
        fs::create_dir_all(source.join("abi")).unwrap();
        fs::create_dir_all(out.join("sub")).unwrap();
        fs::create_dir_all(out.join("contrib")).unwrap();
        for leaf in ["a.c", "b.c", "impl.c"] {
            fs::write(source.join(leaf), "int x;\n").unwrap();
        }
        let pinned = |symbol: &str, crc: &str| {
            kabi_object(&[], format!("1\0crc_pin\0{symbol}\0{crc}\0").as_bytes())
        };
        let gate = |pins: &FeaturePins, scope: &PinScope| {
            check_crc_pins(
                &out,
                &source,
                &recorded::of_dir(&source),
                "tests/demo",
                pins,
                scope,
            )
            .map_err(|e| format!("{e:#}"))
        };
        let none = FeaturePins::default();
        let alone = PinScope::default();
        fs::write(out.join("a.o"), pinned("demo_a", "0x698DDE60")).unwrap();
        fs::write(out.join("b.o"), kabi_object(&[], b"")).unwrap();
        let golden = source.join(crate::kmi::crc_pins::FILE);
        let header = format!("# {}\n", crate::kmi::crc_pins::MARKER);
        let error = gate(&none, &alone).unwrap_err();
        assert!(
            error.contains("feature tests/demo: demo_a: a.o pins its CRC to 0x698DDE60 with a crc_pin kABI rule that abi/crc-pins.txt does not list, nor a crc-pin entry of the vendor's allow/ for a native export or a c-data-export item for a pinned export_var! entry; write the pin as ANDROID_KABI_CRC_PIN(demo_a, <crc>) directly"),
            "{error}"
        );
        fs::write(&golden, format!("{header}0x698dde60\tdemo_a\t2026-12-04\n")).unwrap();
        assert_eq!(gate(&none, &alone).unwrap(), 2);
        // A unit lunar generates carries the #[crc_pin] values of the native exports,
        // which the crc-pin entries of the vendor's allow/ approve; no other value.
        fs::write(out.join("x_glue.gen.o"), pinned("glue_sym", "0x0000ABCD")).unwrap();
        let error = gate(&none, &alone).unwrap_err();
        assert!(
            error.contains("glue_sym: x_glue.gen.o pins its CRC"),
            "{error}"
        );
        assert_eq!(
            gate(&crc_pins(&[("glue_sym", "0x0000abcd")]), &alone).unwrap(),
            3
        );
        let error = gate(&crc_pins(&[("glue_sym", "0x0000abce")]), &alone).unwrap_err();
        assert!(
            error.contains("glue_sym: x_glue.gen.o pins its CRC"),
            "{error}"
        );
        fs::remove_file(out.join("x_glue.gen.o")).unwrap();
        // An object that a [[subdir]] Kbuild compiles under another name (variant.o
        // from impl.c) is read.
        fs::write(
            out.join("sub/variant.o"),
            pinned("variant_sym", "0x00000003"),
        )
        .unwrap();
        let error = gate(&none, &alone).unwrap_err();
        assert!(
            error.contains("variant_sym: sub/variant.o pins its CRC"),
            "{error}"
        );
        // Unless that directory is another planned feature's.
        let nested = PinScope {
            nested: vec![PathBuf::from("sub")],
            ..PinScope::default()
        };
        assert_eq!(gate(&none, &nested).unwrap(), 2);
        fs::remove_file(out.join("sub/variant.o")).unwrap();
        // A feature without contributors owns its contrib/ directory.
        fs::write(
            out.join("contrib/helper.o"),
            pinned("helper_sym", "0x00000004"),
        )
        .unwrap();
        let error = gate(&none, &alone).unwrap_err();
        assert!(
            error.contains("helper_sym: contrib/helper.o pins its CRC"),
            "{error}"
        );
        fs::remove_file(out.join("contrib/helper.o")).unwrap();
        // Another value of the same symbol is not the pin of the golden.
        fs::write(&golden, format!("{header}0x698dde61\tdemo_a\t2026-12-04\n")).unwrap();
        let error = gate(&none, &alone).unwrap_err();
        assert!(error.contains("demo_a: a.o pins its CRC"), "{error}");
        // A golden that does not parse fails too: a malformed row, or no header.
        fs::write(&golden, format!("{header}0x698dde60 demo_a\n")).unwrap();
        assert!(gate(&none, &alone).is_err());
        fs::write(&golden, "0x698dde60\tdemo_a\t2026-12-04\n").unwrap();
        let error = gate(&none, &alone).unwrap_err();
        assert!(error.contains("is not the generated header"), "{error}");
        fs::remove_file(&golden).unwrap();

        // The gate runs before the object glue gate returns early.
        fs::write(
            source.join("build.toml"),
            "[[object]]\nname = \"first\"\nsources = [\"a.c\", \"leaf_a.rs\"]\nwhen = \"enable\"\n[object.glue]\nheaders = [\"linux/srcu.h\"]\n",
        )
        .unwrap();
        let error = check(
            &out,
            &source,
            &recorded::of_dir(&source),
            &out.join("Module.symvers"),
            "tests/demo",
            FeatureMode::Module,
            None,
            &FeaturePins::default(),
            &PinScope::default(),
            None,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("demo_a: a.o pins its CRC to 0x698DDE60"),
            "{error:#}"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_contributor_s_pins_are_checked_in_its_host_s_objects() {
        let base = std::env::temp_dir().join(format!("lunar-contrib-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (host, source) = (base.join("vendor/core/host"), base.join("vendor/oem/ext"));
        let host_dir = base.join("out/core/host");
        fs::create_dir_all(host.join("abi")).unwrap();
        fs::create_dir_all(source.join("abi")).unwrap();
        fs::create_dir_all(&host_dir).unwrap();
        for leaf in ["callbacks.c", "off.c"] {
            fs::write(source.join(leaf), "int x;\n").unwrap();
        }
        fs::write(host.join("main.c"), "int x;\n").unwrap();
        fs::write(host_dir.join("main.o"), kabi_object(&[], b"")).unwrap();
        let none = FeaturePins::default();
        let scope = PinScope {
            contributors: vec![("oem/ext".to_string(), source.clone())],
            ..PinScope::default()
        };
        // Each part of the contributor is off: nothing was compiled, nothing to check.
        assert_eq!(
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap(),
            1
        );
        let staged = host_dir.join("contrib/oem/ext");
        fs::create_dir_all(&staged).unwrap();
        // The host's own object with the same name is not the contributor's, and the
        // contributor's objects are not the host's.
        fs::write(
            host_dir.join("callbacks.o"),
            kabi_object(&[], b"1\0crc_pin\0host_sym\x000x00000003\0"),
        )
        .unwrap();
        let golden = |dir: &Path, line: &str| {
            fs::write(
                dir.join(crate::kmi::crc_pins::FILE),
                format!("# {}\n{line}", crate::kmi::crc_pins::MARKER),
            )
            .unwrap();
        };
        golden(&host, "0x00000003\thost_sym\t2026-12-04\n");
        fs::write(
            staged.join("callbacks.o"),
            kabi_object(&[], b"1\0crc_pin\0walt_cb\x000x0000abcd\0"),
        )
        .unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature oem/ext: walt_cb: callbacks.o pins its CRC to 0x0000abcd"),
            "{error}"
        );
        golden(&source, "0x0000abcd\twalt_cb\t2026-12-04\n");
        assert_eq!(
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap(),
            3
        );
        // Only the directory of an actual contributor is skipped: the rest of contrib/
        // is the host's.
        fs::create_dir_all(host_dir.join("contrib/oem/other")).unwrap();
        fs::write(
            host_dir.join("contrib/oem/other/stray.o"),
            kabi_object(&[], b"1\0crc_pin\0stray_sym\x000x00000005\0"),
        )
        .unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature core/host: stray_sym: contrib/oem/other/stray.o pins its CRC"),
            "{error}"
        );
        fs::remove_dir_all(host_dir.join("contrib/oem/other")).unwrap();
        // The contributor's own gate: it has no staged directory, and that is no error.
        fs::write(
            source.join("build.toml"),
            "contribute = [\n  { host = \"core/host\", object = \"host\", sources = [\"callbacks.c\"], when = \"enable\" },\n]\n",
        )
        .unwrap();
        let own = base.join("out/oem/ext");
        assert_eq!(
            check_crc_pins(
                &own,
                &source,
                &recorded::of_dir(&source),
                "oem/ext",
                &none,
                &PinScope::default()
            )
            .unwrap(),
            0
        );
        // A feature with objects of its own needs its directory.
        fs::write(
            host.join("build.toml"),
            "[[object]]\nname = \"host\"\nsources = [\"main.c\"]\nwhen = \"enable\"\n",
        )
        .unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &base.join("out/none"),
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap_err()
        );
        assert!(error.contains("staged directory"), "{error}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_linked_module_object_may_hold_its_contributors_pins() {
        let base = std::env::temp_dir().join(format!("lunar-linked-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (host, source) = (base.join("vendor/core/host"), base.join("vendor/oem/ext"));
        let host_dir = base.join("out/core/host");
        let staged = host_dir.join("contrib/oem/ext");
        fs::create_dir_all(host.join("abi")).unwrap();
        fs::create_dir_all(source.join("abi")).unwrap();
        fs::create_dir_all(&staged).unwrap();
        let golden = |dir: &Path, line: &str| {
            fs::write(
                dir.join(crate::kmi::crc_pins::FILE),
                format!("# {}\n{line}", crate::kmi::crc_pins::MARKER),
            )
            .unwrap();
        };
        golden(&host, "0x00000003\thost_sym\t2026-12-04\n");
        golden(&source, "0x0000abcd\text_sym\t2026-12-04\n");
        let host_rule = b"1\0crc_pin\0host_sym\x000x00000003\0".as_slice();
        let ext_rule = b"1\0crc_pin\0ext_sym\x000x0000abcd\0".as_slice();
        fs::write(host_dir.join("main.o"), kabi_object(&[], host_rule)).unwrap();
        fs::write(staged.join("trace.o"), kabi_object(&[], ext_rule)).unwrap();
        // Kbuild links the module object host.o from main.o and the contributor's
        // trace.o: it carries both rules.
        fs::write(
            host_dir.join("host.o"),
            kabi_object(&[], &[host_rule, ext_rule].concat()),
        )
        .unwrap();
        let none = FeaturePins::default();
        let scope = PinScope {
            nested: Vec::new(),
            contributors: vec![("oem/ext".to_string(), source.clone())],
            linked: [(PathBuf::from("host.o"), ["oem/ext".to_string()].into())].into(),
        };
        assert_eq!(
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap(),
            3
        );
        // Built in, the host's objects are not linked: an object named host.o is not one.
        let builtin = PinScope {
            linked: BTreeMap::new(),
            ..scope.clone()
        };
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &builtin
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature core/host: ext_sym: host.o pins its CRC to 0x0000abcd"),
            "{error}"
        );
        // Without the contributor in the plan, its pins in host.o are not the host's.
        fs::remove_dir_all(host_dir.join("contrib")).unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &PinScope::default()
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature core/host: ext_sym: host.o pins its CRC to 0x0000abcd"),
            "{error}"
        );
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("trace.o"), kabi_object(&[], ext_rule)).unwrap();
        // Only the linked object of the contributed object may hold them: another
        // object of the host may not.
        fs::write(host_dir.join("main.o"), kabi_object(&[], ext_rule)).unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature core/host: ext_sym: main.o pins its CRC to 0x0000abcd"),
            "{error}"
        );
        fs::write(host_dir.join("main.o"), kabi_object(&[], host_rule)).unwrap();
        // A pin in the linked object that neither golden lists is still refused.
        fs::write(
            host_dir.join("host.o"),
            kabi_object(
                &[],
                &[
                    host_rule,
                    ext_rule,
                    b"1\0crc_pin\0stray_sym\x000x00000005\0",
                ]
                .concat(),
            ),
        )
        .unwrap();
        let error = format!(
            "{:#}",
            check_crc_pins(
                &host_dir,
                &host,
                &recorded::of_dir(&host),
                "core/host",
                &none,
                &scope
            )
            .unwrap_err()
        );
        assert!(
            error.contains("feature core/host: stray_sym: host.o pins its CRC to 0x00000005"),
            "{error}"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn object_glue_takes_no_native_pins() {
        no_glue_pins("tests/demo", &FeaturePins::default()).unwrap();
        assert!(no_glue_pins("tests/demo", &crc_pins(&[("demo", "0x00000001")])).is_err());
        assert!(no_glue_pins("tests/demo", &data_pins("d", "d.c", 4, "0x00000001")).is_err());
        // By-value structs belong to the signature gate, which object glue also passes.
        let sizes = FeaturePins {
            aggregates: [("demo_load".to_string(), 32)].into(),
            ..FeaturePins::default()
        };
        no_glue_pins("tests/demo", &sizes).unwrap();

        // Both entry points refuse them before they read the glue.
        let dir = std::env::temp_dir().join(format!("lunar-glue-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let build = "[[object]]\nname = \"first\"\nsources = [\"leaf_a.rs\"]\nwhen = \"enable\"\nglue = true\n";
        fs::write(dir.join("build.toml"), build).unwrap();
        let mut v2 = V2Feature {
            id: "tests/demo".into(),
            manifest: crate::build::manifest::Manifest::parse(
                "name = \"Demo\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n[preset]\nenable = \"m\"\n",
            )
            .unwrap(),
            options: crate::build::manifest::Options::parse(
                "tests/demo",
                "[enable]\ntype = \"tristate\"\n",
            )
            .unwrap(),
            build: BuildSpec::parse(build).unwrap(),
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Default::default(),
        };
        let refused = "a feature with object glue takes no crc-pin or c-data-export entry";
        for pins in [
            crc_pins(&[("demo", "0x00000001")]),
            data_pins("d", "d.c", 4, "0x00000001"),
        ] {
            let error = stage_generated(&dir, &dir, &mut v2, &pins, &[])
                .unwrap_err()
                .to_string();
            assert!(error.contains(refused), "{error}");
            let error = check(
                &dir,
                &dir,
                &recorded::of_dir(&dir),
                &dir.join("Module.symvers"),
                "tests/demo",
                FeatureMode::Module,
                None,
                &pins,
                &PinScope::default(),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(refused), "{error}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
