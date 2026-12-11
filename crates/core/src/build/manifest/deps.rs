// SPDX-License-Identifier: Apache-2.0
//! Checks of the dependency convention between features.
//!
//! The vendor repository's `STYLE.md` ("Dependencies between features")
//! gives each kind of relation one way to write it, declared in one place,
//! and keeps brand-specific (OEM) code out of generic features. An OEM is a
//! member vendor (`vendor.toml`), and a feature belongs to the vendor whose
//! namespace holds it. These checks find code that does not follow it:
//!
//! - `W-DEP-DUP`: a hand-written `depends` repeats a `requires` target.
//! - `E-SRC-CFGREF`: a source names another feature's Kconfig symbol
//!   without a relation between the two.
//! - `E-OEM-LEAK`: a feature names a feature of a vendor that its own vendor
//!   does not require (relation, Kconfig symbol, exported symbol, installed
//!   header, `<lunar/<segment>/...>` header of that vendor, or `<ns/...>`
//!   header of another repository with features, root namespace `ns`), or
//!   defines a Kconfig symbol with the symbol prefix of such a vendor.
//! - `W-HDR-XFEAT`: a header of another feature is reached by a relative
//!   path or an include directory, or included without a relation.
//! - `W-RUST-XFEAT`: Rust imports from another feature without requiring it,
//!   or builds its own `symbol_get`.
//!
//! The `E-` codes are errors and the `W-` codes lints (`lunar --allow` and
//! `[lints]` adjust the lints).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use lunar_plugin_api::scan::{ExportItem, HeaderFile, ImportFile, NativeExports, Parsed};

use super::check::Unreadable;
use crate::build::facts::FeatureFacts;
use crate::build::feature::{LUNAR_ABI_HEADER, MANIFEST_FILE};
use crate::build::index::{BUILD_FILE, CONFIG_FILE, Target, VendorIndex};
use crate::build::manifest::options::{Reference, parse_reference};
use crate::build::manifest::{Manifest, ParsedFeature};
use crate::build::problem::{Problem, codes, line_of};
use crate::build::rust_runtime;
use crate::kmi::rust_imports::{self, Import, Symbol};

/// The repository-wide tables the checks look things up in.
struct Tables<'a> {
    index: &'a VendorIndex,
    parsed: &'a BTreeMap<String, ParsedFeature>,
    /// Kconfig symbol (without `CONFIG_`) to the feature that defines it.
    symbols: BTreeMap<&'a str, &'a str>,
    /// Exported symbol to the features that export it.
    exports: BTreeMap<String, BTreeSet<&'a str>>,
    rust_symbols: BTreeMap<&'a str, BTreeMap<String, Symbol>>,
    /// The Rust providers whose provider index was not read: why.
    unread_providers: BTreeMap<&'a str, String>,
    export_goldens: BTreeMap<&'a str, BTreeSet<String>>,
    /// Header path below the kernel's `include/` to the features that
    /// install it with `[integrate.headers]` or supply a generated header.
    headers: BTreeMap<String, BTreeSet<&'a str>>,
    /// The Kconfig symbol prefix of each vendor with its ID, longest first.
    prefixes: Vec<(String, &'a str)>,
    /// `<seg>` of `include/lunar/<seg>/...` to the features that install a
    /// header there.
    header_dirs: BTreeMap<String, BTreeSet<&'a str>>,
    /// The last segment of each member vendor's namespace to the vendors:
    /// `<lunar/<seg>/...>` is that vendor's header directory by convention,
    /// installed or not.
    namespace_dirs: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// The root namespace of each repository with features other than
    /// lunar's to its root vendor: `<ns/...>` is a header of that
    /// repository.
    repo_roots: BTreeMap<&'a str, &'a str>,
}

/// Runs the dependency convention checks on the features `is_target`
/// accepts. `contents` holds the sources that were read (relative to the
/// repository root), including Rust sources and export goldens of providers;
/// what the Rust sources import, define and export comes from the source facts
/// of their features.
pub(super) fn check(
    index: &VendorIndex,
    parsed: &BTreeMap<String, ParsedFeature>,
    contents: &BTreeMap<String, Vec<u8>>,
    is_target: &dyn Fn(&str) -> bool,
    unreadable: &mut Unreadable,
) -> Result<Vec<Problem>> {
    let (tables, unread) = Tables::new(index, parsed, contents)?;
    let mut problems = Vec::new();
    for (id, err) in unread {
        unreadable.add(id, err, is_target(id), &mut problems)?;
    }
    for (id, feature) in parsed {
        if !is_target(id) {
            continue;
        }
        let mut checker = Checker {
            tables: &tables,
            id,
            feature,
            problems: &mut problems,
            seen: BTreeSet::new(),
        };
        checker.duplicate_depends();
        checker.relations_to_oems();
        checker.options_to_oems();
        checker.symbols_in_oems();
        checker.include_dirs();
        let Some(indexed) = index.features.get(id) else {
            continue;
        };
        if unreadable.has(id) {
            continue;
        }
        for path in &indexed.paths {
            if !is_scanned(path) {
                continue;
            }
            let file = indexed.file(path);
            if let Some(bytes) = contents.get(&file) {
                let facts = path.ends_with(".rs").then(|| indexed.facts()).transpose()?;
                let text = String::from_utf8_lossy(bytes);
                if let Err(err) = checker.source(&file, path, &text, facts) {
                    unreadable.add(id, err, true, checker.problems)?;
                    break;
                }
            }
        }
    }
    Ok(problems)
}

/// Sources the scans read: C, assembly and Rust outside `patches/`.
fn is_scanned(path: &str) -> bool {
    let source = [".c", ".h", ".S", ".rs"]
        .iter()
        .any(|ext| path.ends_with(ext));
    source && !path.starts_with("patches/")
}

pub(crate) fn is_import_source(path: &str) -> bool {
    path.ends_with(".rs")
        && !path.starts_with("patches/")
        && !super::objects::is_generated_binding(path)
}

impl<'a> Tables<'a> {
    fn new(
        index: &'a VendorIndex,
        parsed: &'a BTreeMap<String, ParsedFeature>,
        contents: &BTreeMap<String, Vec<u8>>,
    ) -> Result<(Self, Vec<(&'a str, anyhow::Error)>)> {
        let mut symbols = BTreeMap::new();
        let mut headers: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        let mut exports: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        let mut rust_sources: BTreeSet<&str> = BTreeSet::new();
        let mut export_goldens: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (id, feature) in parsed {
            for symbol in feature.options.iter().flat_map(|o| o.symbols()) {
                symbols.entry(symbol.as_str()).or_insert(id.as_str());
            }
            if let Some(manifest) = &feature.manifest {
                for target in manifest.integrate.headers.keys() {
                    if let Some(path) = target.strip_prefix("include/") {
                        headers.entry(path.to_string()).or_default().insert(id);
                    }
                }
            }
        }
        // The provider of the Rust runtime installs the default Lunar ABI header.
        if let Some((provider, _)) = index
            .runtime
            .as_ref()
            .and_then(|runtime| parsed.get_key_value(&runtime.feature))
        {
            let path = LUNAR_ABI_HEADER.strip_prefix("include/").unwrap();
            headers
                .entry(path.to_string())
                .or_default()
                .insert(provider.as_str());
        }
        for (file, bytes) in contents {
            let Some(id) = feature_of(index, file) else {
                continue;
            };
            let Some((id, _)) = parsed.get_key_value(id) else {
                continue;
            };
            let Some(path) = file
                .strip_prefix(id.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
            else {
                continue;
            };
            let text = String::from_utf8_lossy(bytes);
            let names: Vec<_> = if super::check::is_export_golden(path) {
                let names: Vec<_> = super::check::golden_names(&text)
                    .map(str::to_string)
                    .collect();
                export_goldens
                    .entry(id.as_str())
                    .or_default()
                    .extend(names.iter().cloned());
                names
            } else if is_import_source(path) {
                rust_sources.insert(id.as_str());
                Vec::new()
            } else if file.ends_with(".c") || file.ends_with(".h") {
                c_exports(&blank(&text, Lang::C, true))
            } else {
                Vec::new()
            };
            for name in names {
                exports.entry(name).or_default().insert(id.as_str());
            }
        }
        let mut rust_symbols = BTreeMap::new();
        let mut unread_providers = BTreeMap::new();
        let mut unread = Vec::new();
        for id in rust_sources {
            let provided = match index.features[id].facts()?.provider_index() {
                Ok(provided) => provided,
                Err(err) if crate::build::facts::is_unread(&err) => {
                    unread_providers.insert(id, format!("{err:#}"));
                    unread.push((id, err));
                    continue;
                }
                Err(err) => return Err(err),
            };
            let found = rust_imports::symbols(provided, export_goldens.get(id));
            for (name, symbol) in &found {
                if matches!(symbol, Symbol::Export(_)) {
                    exports.entry(name.clone()).or_default().insert(id);
                }
            }
            rust_symbols.insert(id, found);
        }
        let mut header_dirs: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for (path, providers) in &headers {
            if let Some((dir, _)) = path.strip_prefix("lunar/").and_then(|p| p.split_once('/')) {
                header_dirs
                    .entry(dir.to_string())
                    .or_default()
                    .extend(providers.iter().copied());
            }
        }
        // Only lunar's members install below include/lunar/; another
        // repository's headers lie below include/<its namespace>/.
        let mut namespace_dirs: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for vendor in index
            .vendors
            .iter()
            .filter(|v| !v.manifest.namespace.is_empty() && index.is_main_repository(v.id()))
        {
            let ns = vendor.manifest.namespace.as_str();
            let last = ns.rsplit('/').next().unwrap_or(ns);
            namespace_dirs.entry(last).or_default().insert(vendor.id());
        }
        let repo_roots = index
            .parts()
            .iter()
            .filter(|part| !part.is_main())
            .map(|part| {
                let root = part.vendors.first().unwrap_or(&part.repo);
                (part.namespace.as_str(), root.as_str())
            })
            .collect();
        let tables = Self {
            index,
            parsed,
            symbols,
            exports,
            rust_symbols,
            unread_providers,
            export_goldens,
            headers,
            prefixes: index.symbol_prefixes(),
            header_dirs,
            namespace_dirs,
            repo_roots,
        };
        Ok((tables, unread))
    }

    /// The feature IDs a relation target stands for (an ID or an alias).
    fn resolve(&self, name: &str) -> Vec<&str> {
        if let Some((id, _)) = self.index.features.get_key_value(name) {
            return vec![id.as_str()];
        }
        self.index
            .aliases
            .get(name)
            .map(|ids| ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    fn manifest(&self, id: &str) -> Option<&Manifest> {
        self.parsed.get(id)?.manifest.as_ref()
    }

    /// The relation targets of every kind that `id` lists, resolved.
    fn related_ids(&self, id: &str) -> BTreeSet<&str> {
        let Some(manifest) = self.manifest(id) else {
            return BTreeSet::new();
        };
        let r = &manifest.relations;
        r.requires
            .iter()
            .chain(&r.optional)
            .chain(&r.corequires)
            .chain(&r.after)
            .chain(&r.conflicts)
            .flat_map(|name| self.resolve(name))
            .collect()
    }

    /// The `requires` targets of `id`, resolved.
    fn requires(&self, id: &str) -> BTreeSet<&str> {
        self.manifest(id)
            .map(|m| {
                m.relations
                    .requires
                    .iter()
                    .flat_map(|name| self.resolve(name))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `from` may name `to`: `from` lists `to` in a relation, or
    /// `to` requires `from`.
    fn related(&self, from: &str, to: &str) -> bool {
        self.related_ids(from).contains(to) || self.requires(to).contains(from)
    }

    fn reexports_from(&self, contributor: &str, host: &str, symbol: &str) -> bool {
        self.parsed.get(contributor).is_some_and(|feature| {
            feature
                .manifest
                .as_ref()
                .is_some_and(|m| m.abi.reexports.iter().any(|name| name == symbol))
                && feature
                    .host()
                    .is_some_and(|target| self.resolve(target).contains(&host))
        })
    }

    /// The feature that defines Kconfig symbol `symbol`; `X_MODULE` stands
    /// for tristate `X`.
    fn symbol_owner(&self, symbol: &str) -> Option<&'a str> {
        self.symbols.get(symbol).copied().or_else(|| {
            let base = symbol.strip_suffix("_MODULE")?;
            self.symbols.get(base).copied()
        })
    }

    /// The vendor whose symbol prefix starts `symbol`, the longest one when
    /// several do. For a symbol no feature defines ([`symbol_owner`]
    /// finds none).
    ///
    /// [`symbol_owner`]: Self::symbol_owner
    fn prefix_vendor(&self, symbol: &str) -> Option<&'a str> {
        self.prefixes
            .iter()
            .find(|(prefix, _)| symbol.len() > prefix.len() && symbol.starts_with(prefix.as_str()))
            .map(|(_, vendor)| *vendor)
    }

    /// Whether features of the vendor of `from` may name features of vendor
    /// `vendor`: the same vendor, or one it requires.
    fn may_name(&self, from: &str, vendor: &str) -> bool {
        self.index.may_depend(self.index.vendor_of(from), vendor)
    }

    /// The vendor of feature `target` when `from` may not name it: `target`
    /// belongs to a vendor that the vendor of `from` does not require.
    fn foreign(&self, from: &str, target: &str) -> Option<&'a str> {
        let theirs = self.index.vendor_of(target);
        (!self.may_name(from, theirs)).then_some(theirs)
    }

    /// The vendor that `#include <header>` reaches into when `from` may not
    /// name it: `header` is `lunar/<seg>/...` and `<seg>` is the last segment
    /// of the namespace of such a vendor, or only features of vendors that
    /// `from` may not name install headers below `include/lunar/<seg>/`.
    /// `<ns/...>` with `ns` the root namespace of another repository with
    /// features is that repository's ([`repo_header_vendor`]).
    ///
    /// [`repo_header_vendor`]: Self::repo_header_vendor
    fn header_vendor(&self, from: &str, header: &str) -> Option<&'a str> {
        let (first, _) = header.split_once('/')?;
        if let Some(root) = self.repo_roots.get(first) {
            return self.repo_header_vendor(from, header, root);
        }
        let (dir, _) = header.strip_prefix("lunar/")?.split_once('/')?;
        if let Some(vendor) = self
            .namespace_dirs
            .get(dir)
            .and_then(|vendors| vendors.iter().find(|v| !self.may_name(from, v)))
        {
            return Some(vendor);
        }
        let installers = self.header_dirs.get(dir)?;
        self.all_foreign(from, installers)
    }

    /// The vendor of the repository with root vendor `root` that
    /// `#include <header>` reaches into when `from` may not name it. A
    /// header a feature installs is judged by the features that install
    /// it ([`Checker::installed_header`]); otherwise by the features that
    /// install headers in its directory, and without any by `root`.
    fn repo_header_vendor(&self, from: &str, header: &str, root: &'a str) -> Option<&'a str> {
        if self.headers.contains_key(header) {
            return None;
        }
        let dir = header.rsplit_once('/').map(|(dir, _)| dir);
        let installers: BTreeSet<&str> = self
            .headers
            .iter()
            .filter(|(path, _)| path.rsplit_once('/').map(|(d, _)| d) == dir)
            .flat_map(|(_, providers)| providers.iter().copied())
            .collect();
        if installers.is_empty() {
            return (!self.may_name(from, root)).then_some(root);
        }
        self.all_foreign(from, &installers)
    }

    /// The vendor of the first of the features `installers` when `from`
    /// may name none of their vendors.
    fn all_foreign(&self, from: &str, installers: &BTreeSet<&str>) -> Option<&'a str> {
        let mut foreign = installers.iter().map(|p| self.foreign(from, p));
        let first = foreign.next()??;
        foreign.all(|v| v.is_some()).then_some(first)
    }

    /// The end of every `E-OEM-LEAK` message.
    fn leak(&self, from: &str, theirs: &str) -> String {
        format!(
            "vendor {} does not require vendor {theirs}",
            self.index.vendor_of(from)
        )
    }
}

/// The feature whose directory holds `path` (relative to the repository
/// root): the longest feature ID that is a directory prefix of it.
fn feature_of<'a>(index: &'a VendorIndex, path: &str) -> Option<&'a str> {
    let mut end = path.len();
    loop {
        let prefix = &path[..end];
        if let Some((id, _)) = index.features.get_key_value(prefix) {
            return Some(id.as_str());
        }
        end = prefix.rfind('/')?;
    }
}

struct Checker<'t, 'a> {
    tables: &'t Tables<'a>,
    id: &'t str,
    feature: &'t ParsedFeature,
    problems: &'t mut Vec<Problem>,
    /// Problems already reported, as (code, file, subject), so each name is
    /// reported once per file.
    seen: BTreeSet<(&'static str, String, String)>,
}

impl Checker<'_, '_> {
    fn warn(
        &mut self,
        code: &'static str,
        file: &str,
        line: Option<usize>,
        subject: &str,
        message: String,
    ) {
        if self
            .seen
            .insert((code, file.to_string(), subject.to_string()))
        {
            self.problems
                .push(Problem::new(code, Some(self.id), file, message).at_line(line));
        }
    }

    /// The line of the first quoted occurrence of `value` in a definition
    /// file of this feature.
    fn line_in(&self, file: &str, value: &str) -> Option<usize> {
        let text = self.tables.index.features.get(self.id)?.texts.get(file)?;
        let offset = text.find(&format!("\"{value}\""))?;
        Some(line_of(text, offset))
    }

    // W-DEP-DUP

    /// `depends.all` of `enable`, or of an option that also depends on
    /// `enable`, repeats the enable symbol of a `requires` target. The tool
    /// adds that dependency itself, so the hand-written one is a second
    /// copy of the relation.
    fn duplicate_depends(&mut self) {
        let Some(options) = &self.feature.options else {
            return;
        };
        let required: BTreeMap<&str, &str> = self
            .tables
            .requires(self.id)
            .into_iter()
            .filter_map(|target| {
                let enable = self
                    .tables
                    .parsed
                    .get(target)?
                    .options
                    .as_ref()?
                    .get("enable")?;
                Some((enable.symbol.as_str(), target))
            })
            .collect();
        if required.is_empty() {
            return;
        }
        let own = options.get("enable").map(|o| o.symbol.as_str());
        let file = format!("{}/{CONFIG_FILE}", self.id);
        for option in &options.list {
            let Some(depends) = &option.spec.depends else {
                continue;
            };
            let positive: Vec<&str> = depends
                .all
                .iter()
                .filter_map(|e| match parse_reference(e) {
                    Some(Reference::Symbol(symbol, None)) => Some(symbol),
                    Some(Reference::Key("enable", None)) => own,
                    _ => None,
                })
                .collect();
            let via_enable = option.key == "enable" || own.is_some_and(|s| positive.contains(&s));
            if !via_enable {
                continue;
            }
            for symbol in positive {
                let Some(&target) = required.get(symbol) else {
                    continue;
                };
                let how = if option.key == "enable" {
                    "lunar adds it to enable".to_string()
                } else {
                    "the option already depends on enable, which lunar makes depend on it"
                        .to_string()
                };
                let subject = format!("{}:{symbol}", option.key);
                self.warn(
                    codes::W_DEP_DUP,
                    &file,
                    Some(option.line),
                    &subject,
                    format!(
                        "option {} depends on {symbol}, the enable symbol of {target}, which relations.requires already lists ({how}); remove it from depends",
                        option.key
                    ),
                );
            }
        }
    }

    // E-OEM-LEAK in the definition files

    /// A feature lists a feature of a vendor that its vendor does not
    /// require in a relation.
    fn relations_to_oems(&mut self) {
        let Some(manifest) = &self.feature.manifest else {
            return;
        };
        let r = &manifest.relations;
        let kinds: [(&str, &Vec<String>); 5] = [
            ("requires", &r.requires),
            ("optional", &r.optional),
            ("corequires", &r.corequires),
            ("after", &r.after),
            ("conflicts", &r.conflicts),
        ];
        let file = format!("{}/{MANIFEST_FILE}", self.id);
        let tables = self.tables;
        for (kind, names) in kinds {
            for name in names {
                let resolved = tables.resolve(name);
                let found = match tables.index.target(name) {
                    Target::Absent(vendor) => (!tables.may_name(self.id, &vendor.id))
                        .then_some((name.as_str(), vendor.id.as_str())),
                    Target::Unknown
                        if tables
                            .index
                            .vendor_entry_of(name)
                            .is_some_and(|v| !v.manifest.namespace.is_empty()) =>
                    {
                        tables
                            .foreign(self.id, name)
                            .map(|vendor| (name.as_str(), vendor))
                    }
                    _ => resolved
                        .into_iter()
                        .find_map(|id| Some((id, tables.foreign(self.id, id)?))),
                };
                let Some((target, theirs)) = found else {
                    continue;
                };
                let line = self.line_in(MANIFEST_FILE, name);
                self.warn(
                    codes::E_OEM_LEAK,
                    &file,
                    line,
                    name,
                    format!(
                        "relations.{kind} names {target}, a feature of vendor {theirs}; {}: the feature of vendor {theirs} declares the relation instead",
                        tables.leak(self.id, theirs)
                    ),
                );
            }
        }
    }

    /// A feature's `depends` or `select` names a symbol of a vendor that its
    /// vendor does not require.
    fn options_to_oems(&mut self) {
        let Some(options) = &self.feature.options else {
            return;
        };
        let file = format!("{}/{CONFIG_FILE}", self.id);
        let mut found = Vec::new();
        for option in &options.list {
            let spec = &option.spec;
            let elements = spec.depends.iter().flat_map(|d| d.elements()).chain(
                spec.select
                    .iter()
                    .flat_map(|s| s.force.iter().chain(&s.suggest)),
            );
            for element in elements {
                if let Some(Reference::Symbol(symbol, _)) = parse_reference(element)
                    && let Some((owner, theirs)) = self.foreign_symbol(symbol)
                {
                    found.push((
                        option.key.clone(),
                        option.line,
                        symbol.to_string(),
                        owner,
                        theirs,
                    ));
                }
            }
        }
        for (key, line, symbol, owner, theirs) in found {
            let leak = self.tables.leak(self.id, &theirs);
            self.warn(
                codes::E_OEM_LEAK,
                &file,
                Some(line),
                &symbol,
                format!("option {key} names {symbol} of {owner}; {leak}"),
            );
        }
    }

    /// A feature defines a Kconfig symbol (an option's or an enum value's)
    /// with the prefix of a vendor that its vendor does not require. Its own
    /// features resolve the symbol to this feature and so would name it
    /// without `E-OEM-LEAK`.
    fn symbols_in_oems(&mut self) {
        let Some(options) = &self.feature.options else {
            return;
        };
        let file = format!("{}/{CONFIG_FILE}", self.id);
        let tables = self.tables;
        for (option, symbol) in options
            .list
            .iter()
            .flat_map(|option| option.symbols().map(move |symbol| (option, symbol)))
        {
            let Some(theirs) = tables.prefix_vendor(symbol) else {
                continue;
            };
            if tables.may_name(self.id, theirs)
                || tables.index.absent_symbol_vendor(symbol).is_some()
            {
                continue;
            }
            let leak = tables.leak(self.id, theirs);
            self.warn(
                codes::E_OEM_LEAK,
                &file,
                Some(option.line),
                symbol,
                format!(
                    "option {} defines {symbol}, which has the symbol prefix of vendor {theirs}; {leak}: rename the feature or the option, whose ID and key the symbol is derived from",
                    option.key,
                ),
            );
        }
    }

    /// The owner of Kconfig symbol `symbol` (`feature <id>` or, for a
    /// symbol no feature defines, `vendor <id>` by its prefix) and its
    /// vendor, when this feature may not name it.
    fn foreign_symbol(&self, symbol: &str) -> Option<(String, String)> {
        let tables = self.tables;
        match tables.symbol_owner(symbol) {
            Some(owner) => {
                let theirs = tables.foreign(self.id, owner)?;
                Some((format!("feature {owner}"), theirs.to_string()))
            }
            // A symbol with the prefix of an absent optional vendor is
            // checked only where that vendor is loaded.
            None if tables.index.absent_symbol_vendor(symbol).is_some() => None,
            None => {
                let theirs = tables.prefix_vendor(symbol)?;
                (!tables.may_name(self.id, theirs))
                    .then(|| (format!("vendor {theirs}"), theirs.to_string()))
            }
        }
    }

    // W-HDR-XFEAT in build.toml

    /// `include_dirs` reaches into another feature's directory.
    fn include_dirs(&mut self) {
        let Some(build) = &self.feature.build else {
            return;
        };
        let file = format!("{}/{BUILD_FILE}", self.id);
        for dir in &build.flags.include_dirs {
            let Some(path) = dir.strip_prefix("lunar/") else {
                continue;
            };
            let Some(other) = feature_of(self.tables.index, path.trim_end_matches('/')) else {
                continue;
            };
            if other == self.id {
                continue;
            }
            let line = self.line_in(BUILD_FILE, dir);
            self.warn(
                codes::W_HDR_XFEAT,
                &file,
                line,
                dir,
                format!(
                    "include_dirs entry {dir:?} reaches into {other}; include the header {other} installs with [integrate.headers] as <lunar/...> instead"
                ),
            );
        }
    }

    /// `export_headers!` of the Rust file `file` (`refs`, its header facts) names a
    /// header another feature installs without a relation to it.
    fn export_headers(&mut self, file: &str, refs: Option<&HeaderFile>) {
        let Some(Parsed::Ok { value: lists }) = refs.map(|refs| &refs.lists) else {
            return;
        };
        for found in lists.iter().flatten() {
            let line = found.line.map(|line| line as usize);
            let what = format!("{} names", self.item("export_headers!"));
            self.installed_header(file, line, &found.header, &what);
        }
    }

    /// Reports the use of installed header `header` (below `include/`)
    /// when another feature installs it and the two are not related.
    fn installed_header(&mut self, file: &str, line: Option<usize>, header: &str, what: &str) {
        let Some(providers) = self.tables.headers.get(header) else {
            return;
        };
        if providers.contains(self.id) {
            return;
        }
        let tables = self.tables;
        if let Some((provider, theirs)) = providers
            .iter()
            .find_map(|p| Some((*p, tables.foreign(self.id, p)?)))
        {
            self.warn(
                codes::E_OEM_LEAK,
                file,
                line,
                header,
                format!(
                    "{what} {header}, which {provider} of vendor {theirs} installs; {}",
                    tables.leak(self.id, theirs)
                ),
            );
            return;
        }
        if providers.iter().any(|p| tables.related(self.id, p)) {
            return;
        }
        let names: Vec<&str> = providers.iter().copied().collect();
        self.warn(
            codes::W_HDR_XFEAT,
            file,
            line,
            header,
            format!(
                "{what} {header}, which {} installs, but no relation names it; add it to relations.requires or relations.optional",
                names.join(", ")
            ),
        );
    }

    // Source scans

    /// The source scans of the source `file` (relative to the repository root; `path`
    /// relative to the feature) with text `text`; `facts` are the source facts of the
    /// feature, for a Rust source.
    fn source(
        &mut self,
        file: &str,
        path: &str,
        text: &str,
        facts: Option<&FeatureFacts>,
    ) -> Result<()> {
        let lang = if file.ends_with(".rs") {
            Lang::Rust
        } else {
            Lang::C
        };
        let code = blank(text, lang, false);
        self.config_references(file, &code);
        self.oem_exports(file, &code);
        match (lang, facts) {
            (Lang::Rust, Some(facts)) => {
                let refs = facts.header_refs()?.files.iter().find(|f| f.path == path);
                self.export_headers(file, refs);
                let provider = self
                    .tables
                    .index
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.is_provider(self.id));
                if !provider && !super::objects::is_generated_binding(file) {
                    let imports = facts.imports()?.files.iter().find(|f| f.path == path);
                    self.rust_imports(file, imports);
                    self.rust_symbol_lookups(file, &code);
                }
            }
            _ => self.includes(file, &blank(text, Lang::C, true)),
        }
        Ok(())
    }

    /// `CONFIG_<symbol>` of another feature without a relation
    /// (`E-SRC-CFGREF`), or of a vendor that the vendor of this feature does
    /// not require (`E-OEM-LEAK`). A symbol no feature defines counts only
    /// with the symbol prefix of a vendor.
    fn config_references(&mut self, file: &str, code: &str) {
        for (offset, word) in identifiers(code) {
            let Some(symbol) = word.strip_prefix("CONFIG_") else {
                continue;
            };
            let owner = self.tables.symbol_owner(symbol);
            if owner.is_none()
                && !self
                    .tables
                    .prefixes
                    .iter()
                    .any(|(prefix, _)| symbol.starts_with(prefix.as_str()))
            {
                continue;
            }
            if owner == Some(self.id) {
                continue;
            }
            let line = Some(line_of(code, offset));
            if let Some((what, theirs)) = self.foreign_symbol(symbol) {
                let leak = self.tables.leak(self.id, &theirs);
                self.warn(
                    codes::E_OEM_LEAK,
                    file,
                    line,
                    word,
                    format!("{word} belongs to {what}; {leak}: put the code behind a hook the feature of vendor {theirs} implements"),
                );
                continue;
            }
            let Some(owner) = owner else {
                continue;
            };
            let index = self.tables.index;
            if index.is_test(owner) && !index.is_test(self.id) {
                self.warn(
                    codes::E_SRC_CFGREF,
                    file,
                    line,
                    word,
                    format!("{word} is a symbol of test fixture {owner}; production code never depends on tests/, whatever the relations say"),
                );
                continue;
            }
            if self.tables.related(self.id, owner) {
                continue;
            }
            self.warn(
                codes::E_SRC_CFGREF,
                file,
                line,
                word,
                format!(
                    "{word} is a symbol of {owner}, but no relation connects {} and {owner}; declare it in relations (requires, optional, corequires or after)",
                    self.id
                ),
            );
        }
    }

    /// A feature's source names a symbol that a feature of a vendor its
    /// vendor does not require exports.
    fn oem_exports(&mut self, file: &str, code: &str) {
        let tables = self.tables;
        for (offset, word) in identifiers(code) {
            let Some(owners) = tables.exports.get(word) else {
                continue;
            };
            if owners.contains(self.id) {
                continue;
            }
            // A test fixture of another vendor that exports a symbol a
            // feature this one may name also exports (a stand-in for a stock
            // provider, like the root tests/) stands in for that provider;
            // naming the symbol is not a call into that vendor. Any other
            // export of such a fixture is that vendor's code.
            let stand_in = owners
                .iter()
                .any(|owner| tables.foreign(self.id, owner).is_none());
            let Some((oem, theirs)) = owners.iter().find_map(|owner| {
                let theirs = tables.foreign(self.id, owner)?;
                (!(stand_in && tables.index.is_test(owner))
                    && !tables.reexports_from(owner, self.id, word))
                .then_some((*owner, theirs))
            }) else {
                continue;
            };
            self.warn(
                codes::E_OEM_LEAK,
                file,
                Some(line_of(code, offset)),
                word,
                format!(
                    "{word} is exported by {oem} of vendor {theirs}; {}: call a hook the feature of vendor {theirs} implements",
                    tables.leak(self.id, theirs)
                ),
            );
        }
    }

    /// `#include` lines: a relative path into another feature, a
    /// `<lunar/<seg>/...>` header of a vendor that this feature's vendor
    /// does not require ([`Tables::header_vendor`]), and installed headers
    /// of unrelated features.
    fn includes(&mut self, file: &str, text: &str) {
        let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
        for (number, line) in text.lines().enumerate() {
            let line_no = Some(number + 1);
            let Some(rest) = line.trim_start().strip_prefix('#') else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix("include") else {
                continue;
            };
            let rest = rest.trim_start();
            if let Some(quoted) = rest.strip_prefix('"').and_then(|r| r.split('"').next()) {
                if !quoted.contains("..") {
                    continue;
                }
                let Some(target) = normalize(dir, quoted) else {
                    continue;
                };
                let Some(other) = feature_of(self.tables.index, &target) else {
                    continue;
                };
                if other == self.id {
                    continue;
                }
                self.warn(
                    codes::W_HDR_XFEAT,
                    file,
                    line_no,
                    quoted,
                    format!(
                        "#include \"{quoted}\" reaches into {other} by a relative path; include the header {other} installs as <lunar/...> instead"
                    ),
                );
            } else if let Some(header) = rest.strip_prefix('<').and_then(|r| r.split('>').next()) {
                if let Some(theirs) = self.tables.header_vendor(self.id, header) {
                    let leak = self.tables.leak(self.id, theirs);
                    self.warn(
                        codes::E_OEM_LEAK,
                        file,
                        line_no,
                        header,
                        format!("#include <{header}> is a header of vendor {theirs}; {leak}"),
                    );
                    continue;
                }
                self.installed_header(file, line_no, header, "#include names");
            }
        }
    }

    /// The imports and bare `extern` blocks of the Rust file `file`, by its import facts
    /// `imports`.
    fn rust_imports(&mut self, file: &str, imports: Option<&ImportFile>) {
        let Some(imports) = imports else {
            return;
        };
        let import = self.item("import!");
        for line in &imports.bare_externs {
            self.rust_error(file, *line as usize, format!("bare extern block; use a C header with bindgen for C declarations or {import} for feature and stock module imports"));
        }
        for site in &imports.imports {
            let line = site.line as usize;
            match &site.import {
                Parsed::Ok { value } => self.check_rust_import(file, line, value),
                Parsed::Error { message } => {
                    self.rust_error(file, line, format!("{import}: {message}"));
                }
            }
        }
    }

    fn check_rust_import(&mut self, file: &str, line: usize, import: &Import) {
        let tables = self.tables;
        let named = self.item("import!");
        let provider = import.provider.as_str();
        let absent = !import.stock
            && matches!(
                tables.index.target(provider),
                Target::Absent(vendor) if tables.may_name(self.id, &vendor.id)
            );
        if !import.stock && !absent && !tables.parsed.contains_key(provider) {
            self.rust_error(
                file,
                line,
                format!("{named} names unknown feature {provider:?}"),
            );
            return;
        }
        // `relations.requires` holds the provider unless the feature wrote it in
        // `optional` or `corequires` ([`super::derive::requires`]).
        let written_elsewhere = tables.manifest(self.id).is_some_and(|m| {
            m.relations
                .optional
                .iter()
                .chain(&m.relations.corequires)
                .any(|id| id == provider)
        });
        let required = written_elsewhere
            || if absent {
                tables
                    .manifest(self.id)
                    .is_some_and(|m| m.relations.requires.iter().any(|id| id == provider))
            } else {
                !import.stock && tables.requires(self.id).contains(provider)
            };
        if !import.stock && provider != self.id && !required {
            self.warn(
                codes::W_RUST_XFEAT,
                file,
                Some(line),
                provider,
                format!("{named} imports from {provider}; add that feature to relations.requires"),
            );
        }
        for item in &import.items {
            for name in &item.links {
                if name.contains("symbol_get") || item.name.contains("symbol_get") {
                    self.warn(
                        codes::W_RUST_XFEAT,
                        file,
                        Some(line),
                        name,
                        format!(
                            "{named} declares {name}; use the symbol lookup of {}",
                            rust_runtime::crate_text(self.krate())
                        ),
                    );
                }
                if absent {
                    // The provider is not loaded: its definitions and
                    // expected exports are checked where it is.
                    continue;
                }
                if import.stock {
                    let owners =
                        tables
                            .exports
                            .get(name)
                            .into_iter()
                            .flatten()
                            .copied()
                            .chain(tables.rust_symbols.iter().filter_map(|(&id, symbols)| {
                                symbols.contains_key(name).then_some(id)
                            }));
                    let counts =
                        |id: &&str| tables.index.is_test(self.id) || !tables.index.is_test(id);
                    let owners: BTreeSet<_> = owners.filter(counts).collect();
                    if !owners.is_empty() {
                        let owners = owners.into_iter().collect::<Vec<_>>().join(", ");
                        self.rust_error(file, line, format!("{named} stock: {provider:?} names {name}, which a loaded feature defines ({owners}); name the feature provider"));
                        continue;
                    }
                    // A feature whose definitions were not read may define
                    // it: who owns the symbol is not known.
                    let unread = tables.unread_providers.iter().find(|(id, _)| counts(id));
                    if let Some((id, why)) = unread {
                        self.rust_error(
                            file,
                            line,
                            format!("{named} stock: {provider:?} names {name}, which {id} may define: {why}"),
                        );
                    }
                    continue;
                }
                if let Some(why) = tables.unread_providers.get(provider) {
                    // What the provider defines is not known.
                    self.rust_error(file, line, format!("{named} {name} from {provider}: {why}"));
                    continue;
                }
                let symbol = tables
                    .rust_symbols
                    .get(provider)
                    .and_then(|symbols| symbols.get(name));
                let exported = tables
                    .export_goldens
                    .get(provider)
                    .is_some_and(|names| names.contains(name));
                if let Some(symbol) = symbol.filter(|_| exported) {
                    if let Err(err) = symbol.check(item.signature.as_ref()) {
                        self.rust_error(
                            file,
                            line,
                            format!("{named} {name} from {provider}: {err:#}"),
                        );
                    }
                } else {
                    self.rust_error(file, line, format!("{named} {name} from {provider}: the symbol needs a Rust definition and an entry in the provider's expected-exports golden"));
                }
            }
        }
    }

    fn rust_symbol_lookups(&mut self, file: &str, code: &str) {
        for (offset, word) in identifiers(code) {
            let is_macro = code[offset + word.len()..].starts_with('!');
            if word == "__symbol_get" || (word == "symbol_get" && !is_macro) {
                self.warn(
                    codes::W_RUST_XFEAT,
                    file,
                    Some(line_of(code, offset)),
                    word,
                    format!(
                        "calls {word} directly; use the symbol lookup of {}",
                        rust_runtime::crate_text(self.krate())
                    ),
                );
            }
        }
    }

    /// How messages name the item `item` of the Rust runtime ([`rust_runtime::item`]).
    fn item(&self, item: &str) -> String {
        rust_runtime::item(self.krate(), item)
    }

    /// The first crate of the Rust runtime, by which messages name it.
    fn krate(&self) -> Option<&str> {
        self.tables
            .index
            .runtime
            .as_ref()
            .map(rust_runtime::Runtime::crate_name)
    }

    fn rust_error(&mut self, file: &str, line: usize, message: impl Into<String>) {
        self.problems
            .push(Problem::new(codes::E_RUST, Some(self.id), file, message).at_line(Some(line)));
    }
}

/// Joins relative path `rel` to directory `dir` and resolves `.` and `..`;
/// `None` when it leaves the repository.
fn normalize(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    C,
    Rust,
}

/// `text` with comments (and, unless `keep_strings`, string and character
/// literals) replaced by spaces; newlines and byte offsets are kept.
fn blank(text: &str, lang: Lang, keep_strings: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let erase = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"//") {
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |p| i + p);
            erase(&mut out, i, end);
            i = end;
        } else if rest.starts_with(b"/*") {
            // Rust block comments nest; C ones do not.
            let mut depth = 0usize;
            let mut j = i;
            while j < bytes.len() {
                if bytes[j..].starts_with(b"/*") && (depth == 0 || lang == Lang::Rust) {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            erase(&mut out, i, j.min(bytes.len()));
            i = j;
        } else if lang == Lang::Rust && raw_string_start(rest).is_some() {
            let (hashes, open) = raw_string_start(rest).unwrap_or_default();
            let close: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', hashes))
                .collect();
            let body = i + open;
            let end = bytes[body..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(bytes.len(), |p| body + p + close.len());
            if !keep_strings {
                erase(&mut out, i, end);
            }
            i = end;
        } else if rest[0] == b'"' || (rest[0] == b'\'' && is_char_literal(rest, lang)) {
            let quote = rest[0];
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != quote {
                if bytes[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(bytes.len());
            if !keep_strings {
                erase(&mut out, i, end);
            }
            i = end;
        } else if rest[0].is_ascii_alphanumeric() || rest[0] == b'_' {
            // Skip a whole word so a quote or `r` inside it starts nothing.
            let end = rest
                .iter()
                .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
                .map_or(bytes.len(), |p| i + p);
            i = end;
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

/// For a Rust raw string at the start of `rest` (`r"`, `r#"`, `br"`...),
/// the number of `#` and the length of the opening.
fn raw_string_start(rest: &[u8]) -> Option<(usize, usize)> {
    let after_b = rest.strip_prefix(b"b").unwrap_or(rest);
    let after_r = after_b.strip_prefix(b"r")?;
    let hashes = after_r.iter().take_while(|&&b| b == b'#').count();
    (after_r.get(hashes) == Some(&b'"')).then(|| (hashes, rest.len() - after_r.len() + hashes + 1))
}

/// Whether the `'` at the start of `rest` opens a character literal rather
/// than a Rust lifetime or label.
fn is_char_literal(rest: &[u8], lang: Lang) -> bool {
    match lang {
        // A C literal closes on its line; an apostrophe in an #error or
        // #warning text does not open one.
        Lang::C => rest[1..]
            .iter()
            .take_while(|&&b| b != b'\n')
            .enumerate()
            .any(|(i, &b)| {
                b == b'\'' && (i == 0 || rest[i] != b'\\' || (i >= 2 && rest[i - 1] == b'\\'))
            }),
        Lang::Rust => match rest.get(1) {
            Some(b'\\') => true,
            Some(&first) => {
                // 'x' is a literal; 'a without a closing quote is a lifetime.
                let width = match first {
                    0xf0..=0xff => 4,
                    0xe0..=0xef => 3,
                    0xc0..=0xdf => 2,
                    _ => 1,
                };
                rest.get(1 + width) == Some(&b'\'')
            }
            None => false,
        },
    }
}

/// The identifiers of `code` with their byte offsets.
fn identifiers(code: &str) -> impl Iterator<Item = (usize, &str)> {
    let bytes = code.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                return Some((start, &code[start..i]));
            }
            if b.is_ascii_digit() {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                continue;
            }
            i += 1;
        }
        None
    })
}

/// The identifier that follows offset `from` in `code`, skipping spaces.
fn next_identifier(code: &str, from: usize) -> Option<(usize, &str)> {
    let start = from + code[from..].len() - code[from..].trim_start().len();
    let len = code[start..]
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    (len > 0).then(|| (start, &code[start..start + len]))
}

/// The names that source file `path` of a feature exports with `text`:
/// `EXPORT_SYMBOL*` in C, `#[lunar::export]` in Rust, by the export facts
/// `exports` of the feature; none for other files.
pub(crate) fn source_exports(path: &str, text: &str, exports: &NativeExports) -> Vec<String> {
    if path.ends_with(".rs") {
        exports
            .files
            .iter()
            .filter(|file| file.path == path)
            .flat_map(|file| &file.items)
            .filter_map(|item| match item {
                ExportItem::Bridge {
                    name: Parsed::Ok { value },
                    ..
                } => Some(value.name.clone()),
                ExportItem::Native {
                    declared: Parsed::Ok { value },
                } => Some(value.name.clone()),
                _ => None,
            })
            .collect()
    } else if path.ends_with(".c") || path.ends_with(".h") {
        c_exports(&blank(text, Lang::C, true))
    } else {
        Vec::new()
    }
}

/// The names in `EXPORT_SYMBOL*(name)` of C code.
fn c_exports(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (offset, word) in identifiers(code) {
        if !word.starts_with("EXPORT_SYMBOL") && !word.starts_with("EXPORT_PER_CPU_SYMBOL") {
            continue;
        }
        let after = offset + word.len();
        let rest = code[after..].trim_start();
        if let Some(inner) = rest.strip_prefix('(') {
            let from = code.len() - inner.len();
            if let Some((_, name)) = next_identifier(code, from) {
                names.push(name.to_string());
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The feature of the tests' Rust runtime.
    const LUNAR_CRATE: &str = "rust/lunar";

    fn parsed_feature(id: &str, extra: &str) -> (String, ParsedFeature) {
        parsed_feature_in(id, "\"builtin\"", extra)
    }

    fn parsed_feature_in(id: &str, modes: &str, extra: &str) -> (String, ParsedFeature) {
        let manifest = Manifest::parse(&format!(
            "name = {id:?}\n[license]\nspdx = \"GPL-2.0\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [{modes}]\nbranches = [\"*\"]\n{extra}"
        ))
        .unwrap();
        (
            id.to_string(),
            ParsedFeature {
                id: id.to_string(),
                manifest: Some(manifest),
                ..Default::default()
            },
        )
    }

    #[test]
    fn lunar_owns_the_optional_abi_header() {
        let parsed = BTreeMap::from([
            parsed_feature(LUNAR_CRATE, ""),
            parsed_feature(
                "oems/example/consumer",
                "[integrate.headers]\n\"include/lunar/optional_abi.h\" = \"build_abi.h\"\n\"include/lunar/private.h\" = \"private.h\"\n",
            ),
        ]);
        let mut index = VendorIndex::default();
        index.runtime = Some(crate::build::rust_runtime::lunar());
        index.vendors =
            crate::build::index::test_vendors(&[("lunar-example", "oems/example", &["lunar"])]);
        let (tables, _) = Tables::new(&index, &parsed, &BTreeMap::new()).unwrap();
        let mut problems = Vec::new();
        let mut checker = Checker {
            tables: &tables,
            id: LUNAR_CRATE,
            feature: &parsed[LUNAR_CRATE],
            problems: &mut problems,
            seen: BTreeSet::new(),
        };
        checker.includes(
            "rust/lunar/witness.c",
            "#include <lunar/optional_abi.h>\n#include <lunar/private.h>\n",
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].code, codes::E_OEM_LEAK);
        assert!(problems[0].message.contains("lunar/private.h"));
    }

    #[test]
    fn blank_removes_comments_and_strings() {
        let c = "a /* CONFIG_X */ b // CONFIG_Y\n\"CONFIG_Z\" c 'x'";
        let out = blank(c, Lang::C, false);
        assert_eq!(out.len(), c.len());
        assert!(!out.contains("CONFIG"));
        assert!(out.contains('a') && out.contains('b') && out.contains('c'));
        let kept = blank(c, Lang::C, true);
        assert!(kept.contains("\"CONFIG_Z\""));
    }

    #[test]
    fn blank_keeps_rust_lifetimes_and_nested_comments() {
        let rs = "fn f<'a>(x: &'a u8) /* outer /* inner */ CONFIG_A */ { CONFIG_B; let c = 'q'; r#\"CONFIG_C\"#; }";
        let out = blank(rs, Lang::Rust, false);
        assert!(!out.contains("CONFIG_A"));
        assert!(out.contains("CONFIG_B"));
        assert!(!out.contains("CONFIG_C"));
        assert!(out.contains("&'a u8"));
    }

    #[test]
    fn c_apostrophe_outside_a_literal() {
        let c = "#error don't\nint x = IS_ENABLED(CONFIG_A);\nchar q = '\\'';\n";
        let out = blank(c, Lang::C, false);
        assert!(out.contains("CONFIG_A"));
        assert!(!out.contains("'\\''"));
    }

    #[test]
    fn exports_from_c() {
        let c = "int foo(void);\nEXPORT_SYMBOL_GPL(foo);\nEXPORT_SYMBOL( bar );\n";
        assert_eq!(c_exports(c), ["foo", "bar"]);
        let none = NativeExports::default();
        assert_eq!(source_exports("x.c", c, &none), ["foo", "bar"]);
    }

    fn import_problems(consumer: &str, source: &str, requires: &str) -> Vec<Problem> {
        import_problems_with(consumer, source, requires, &|_, _| {})
    }

    /// [`import_problems`] with the facts of each feature changed by `edit`.
    fn import_problems_with(
        consumer: &str,
        source: &str,
        requires: &str,
        edit: &dyn Fn(&str, &mut FeatureFacts),
    ) -> Vec<Problem> {
        let runtime = crate::build::rust_runtime::lunar();
        import_problems_in(&runtime, consumer, source, requires, edit)
    }

    /// [`import_problems_with`] in a vendor tree with the Rust runtime `runtime`.
    fn import_problems_in(
        runtime: &crate::build::rust_runtime::Runtime,
        consumer: &str,
        source: &str,
        requires: &str,
        edit: &dyn Fn(&str, &mut FeatureFacts),
    ) -> Vec<Problem> {
        use crate::build::facts::FactState;
        use crate::build::index::IndexedFeature;

        let parsed = BTreeMap::from([
            parsed_feature(consumer, requires),
            parsed_feature("core/provider", ""),
            parsed_feature("tests/provider", ""),
        ]);
        let provider = r#"
            use lunar::task::Task;
            #[lunar::export(gpl, symbol = by_task)]
            fn accepts(task: &Task) -> bool { true }
            #[lunar::export(gpl, symbol = by_offset)]
            fn read_offset(offset: lunar::ffi::c_ulong) -> i32 { 0 }
            #[lunar::export(c_header, symbol = public_add, id = bridge_add)]
            fn add(value: i32) -> i32 { value }
            lunar::params! {
                LEVEL: u32 { symbol: true },
                ENABLE: bool { default: gate, symbol: "gate" },
            }
            lunar::export_var! { VALUE: i32 { symbol: value, gpl: true } }
            #[unsafe(export_name = "renamed_data")]
            static FLAG: bool = false;
            #[no_mangle] extern "C" fn unchecked() {}
            #[no_mangle] static NO_GOLDEN: bool = false;
        "#;
        let golden = [
            "by_task",
            "by_offset",
            "public_add",
            "bridge_add",
            "level",
            "gate",
            "value",
            "renamed_data",
            "unchecked",
            "NO_SOURCE",
        ]
        .iter()
        .map(|name| format!("0x00000000\t{name}\t-\tEXPORT_SYMBOL_GPL\n"))
        .collect::<String>();
        let files = [
            (consumer, "main.rs", source),
            (
                consumer,
                "ffi/ffi_bindings_generated.rs",
                r#"extern "C" { fn local(); }"#,
            ),
            ("core/provider", "main.rs", provider),
            ("core/provider", "abi/expected-exports.symvers", &golden),
            (
                "tests/provider",
                "helper.c",
                "EXPORT_SYMBOL_GPL(stock_test_only);",
            ),
        ];
        let mut index = VendorIndex::default();
        index.runtime = Some(runtime.clone());
        index.features.extend(parsed.keys().map(|id| {
            let own: Vec<(&str, &str)> = files
                .iter()
                .filter(|(owner, _, _)| *owner == id)
                .map(|(_, path, text)| (*path, *text))
                .collect();
            let mut facts = crate::build::facts::recorded::facts(&own, None);
            edit(id, &mut facts);
            (
                id.clone(),
                IndexedFeature {
                    id: id.clone(),
                    texts: BTreeMap::new(),
                    paths: own.iter().map(|(path, _)| (*path).to_string()).collect(),
                    aliases: Vec::new(),
                    visibility: None,
                    facts: FactState::ready(facts),
                },
            )
        }));
        let contents = files
            .into_iter()
            .map(|(id, path, text)| (format!("{id}/{path}"), text.as_bytes().to_vec()))
            .collect();
        let mut unreadable = Unreadable::default();
        check(
            &index,
            &parsed,
            &contents,
            &|id| id == consumer,
            &mut unreadable,
        )
        .unwrap()
    }

    #[test]
    fn bare_extern_blocks_are_errors_even_under_cfg_and_inside_functions() {
        let source = r##"
            extern "C" { fn first(); }
            fn local() { extern { static DATA: i32; } }
            #[cfg(any())]
            unsafe extern r#"C"# { fn third(); }
            extern "C" fn definition() {}
            type Callback = unsafe extern "C" fn();
            // extern "C" { fn commented(); }
            const TEXT: &str = r#"extern { fn quoted(); }"#;
        "##;
        for feature in ["core/consumer", "tests/consumer"] {
            let found = import_problems(feature, source, "");
            assert_eq!(found.len(), 3, "{found:?}");
            assert!(found.iter().all(|p| p.code == codes::E_RUST
                && p.line.is_some()
                && p.message.contains("bindgen")
                && p.message.contains("lunar::import!")));
        }
        assert!(import_problems(LUNAR_CRATE, source, "").is_empty());
    }

    #[test]
    fn imports_check_native_legacy_data_and_link_names() {
        let imports = r##"
            lunar::import! {
                from: r#"core/provider"#,
                /// Function with a public C name.
                #[cfg(any())]
                #[cfg_attr(any(), link_name = "public_add")]
                #[link_name = "bridge_add"]
                fn local_add(argument: lunar::ffi::c_int) -> i32;
                #[link_name = "by_task"] fn first(task: *mut b::task_struct) -> bool;
                #[link_name = "by_task"] fn second(task: *mut bindings::task_struct) -> bool;
                fn by_task(task: *mut ::lunar::bindings::task_struct) -> bool;
                fn by_offset(offset: usize) -> i32;
                static level: u32;
                static mut gate: bool;
                static value: i32;
                static renamed_data: bool;
                fn unchecked(value: i64);
            }
            lunar::import! { stock: "sample-module", fn stock_test_only(); }
        "##;
        assert!(
            import_problems(
                "core/consumer",
                imports,
                "[relations]\nrequires = [\"core/provider\"]\n"
            )
            .is_empty()
        );
        let found = import_problems("core/consumer", imports, "");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::W_RUST_XFEAT);
        assert!(found[0].message.contains("relations.requires"));
    }

    #[test]
    fn an_import_from_a_provider_whose_facts_were_not_read_says_so() {
        use crate::build::facts::Unread;
        let requires = "[relations]\nrequires = [\"core/provider\"]\n";
        let source =
            r#"lunar::import! { from: "core/provider", fn by_offset(value: u32) -> i32; }"#;
        let found = import_problems_with("core/consumer", source, requires, &|id, facts| {
            if id == "core/provider" {
                let why = "the plugin does not answer provider_index".to_string();
                facts.provider_index = Err(Unread::of_chain(vec![why]));
            }
        });
        let found: Vec<String> = found
            .iter()
            .map(|p| format!("{} {}", p.code, p.message))
            .collect();
        assert_eq!(
            found,
            [format!(
                "{} lunar::import! by_offset from core/provider: cannot read the provider_index facts of the sources: the plugin does not answer provider_index",
                codes::E_RUST
            )]
        );
    }

    #[test]
    fn a_stock_import_that_a_provider_whose_facts_were_not_read_may_define_says_so() {
        use crate::build::facts::Unread;
        let source = r#"lunar::import! { stock: "sample-module", fn orphan(); }"#;
        let unread = |id: &str, facts: &mut FeatureFacts| {
            if id == "core/provider" {
                let why = "the plugin does not answer provider_index".to_string();
                facts.provider_index = Err(Unread::of_chain(vec![why]));
            }
        };
        // With every provider read, no loaded feature defines it.
        let found = import_problems_with("core/consumer", source, "", &|_, _| {});
        assert!(found.is_empty(), "{found:?}");
        // core/provider is not checked, and what it defines is not known.
        let found: Vec<String> = import_problems_with("core/consumer", source, "", &unread)
            .iter()
            .map(|p| format!("{} {}", p.code, p.message))
            .collect();
        assert_eq!(
            found,
            [format!(
                "{} lunar::import! stock: \"sample-module\" names orphan, which core/provider may define: cannot read the provider_index facts of the sources: the plugin does not answer provider_index",
                codes::E_RUST
            )]
        );
    }

    #[test]
    fn bad_import_providers_names_kinds_and_signatures_are_errors() {
        let requires = "[relations]\nrequires = [\"core/provider\"]\n";
        for (import, diagnostic) in [
            (r#"from: "core/missing", fn call();"#, "unknown feature"),
            (
                r#"from: "core/provider", fn missing();"#,
                "needs a Rust definition",
            ),
            (
                r#"from: "core/provider", static NO_SOURCE: bool;"#,
                "needs a Rust definition",
            ),
            (
                r#"from: "core/provider", static NO_GOLDEN: bool;"#,
                "expected-exports golden",
            ),
            (
                r#"from: "core/provider", fn by_task(value: *const b::task_struct) -> bool;"#,
                "signature mismatch",
            ),
            (
                r#"from: "core/provider", fn by_offset(value: u32) -> i32;"#,
                "signature mismatch",
            ),
            (
                r#"from: "core/provider", fn public_add(value: u32) -> i32;"#,
                "signature mismatch",
            ),
            (
                r#"from: "core/provider", static by_task: bool;"#,
                "provider defines a function",
            ),
            (
                r#"from: "core/provider", fn level();"#,
                "provider defines data",
            ),
            (
                r#"stock: "sample-module", #[link_name = "by_task"] fn alias();"#,
                "loaded feature defines",
            ),
            (
                r#"stock: "sample-module", #[link_name = concat!("a", "b")] fn call();"#,
                "link_name takes a string literal",
            ),
            (
                r#"stock: "sample-module", #[cfg_attr(any(), link_name = 42)] fn call();"#,
                "link_name takes a string literal",
            ),
            (
                r#"stock: "sample-module", safe fn call();"#,
                "expected a foreign function",
            ),
            (r#"from: "core/provider","#, "no imported declarations"),
            (r#"stock: 42, fn call();"#, "expected a string literal"),
        ] {
            let source = format!("lunar::import! {{ {import} }}");
            let found = import_problems("core/consumer", &source, requires);
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            assert_eq!(found[0].code, codes::E_RUST);
            assert!(found[0].message.contains(diagnostic), "{found:?}");
        }
        let found = import_problems(
            "core/consumer",
            r#"import! { from: "core/provider", fn call(); }"#,
            requires,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::E_RUST);
        assert!(found[0].message.contains("use the full path"));
    }

    // Guard: the messages name the runtime's macros and crate by its first
    // crate, never by lunar's.
    #[test]
    fn the_messages_name_the_runtime_by_its_first_crate() {
        let mut runtime = crate::build::rust_runtime::lunar();
        runtime.declared.crates = vec!["rt".to_string()];
        let none = |_: &str, _: &mut FeatureFacts| {};
        let source = r#"lunar::import! { from: "core/missing", fn call(); }"#;
        let found = import_problems_in(&runtime, "core/consumer", source, "", &none);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].message,
            "rt::import! names unknown feature \"core/missing\""
        );
        let source = "fn use_lookup() { __symbol_get(); }";
        let found = import_problems_in(&runtime, "core/consumer", source, "", &none);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].message,
            "calls __symbol_get directly; use the symbol lookup of the rt crate"
        );
    }

    #[test]
    fn direct_symbol_get_still_warns() {
        let found = import_problems("core/consumer", "fn use_lookup() { __symbol_get(); }", "");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::W_RUST_XFEAT);
    }

    #[test]
    fn paths_and_layers() {
        assert_eq!(
            normalize("a/b/c", "../../d/e.h").as_deref(),
            Some("a/d/e.h")
        );
        assert_eq!(normalize("a", "../../x.h"), None);
    }

    #[test]
    fn headers_and_names_of_another_repository_follow_its_namespace() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[("lunar-oem", "oems/oem", &["lunar"])]);
        crate::build::index::test_add_repository(
            &mut index,
            "acme",
            "acme",
            &[("acme-oem", "acme/oem", &["acme"])],
        );
        let parsed = BTreeMap::new();
        let (tables, _) = Tables::new(&index, &parsed, &BTreeMap::new()).unwrap();
        // include/lunar/oem/ is lunar-oem's alone, not acme-oem's.
        assert_eq!(tables.header_vendor("oems/oem/x", "lunar/oem/x.h"), None);
        assert_eq!(
            tables.header_vendor("sched/x", "lunar/oem/x.h"),
            Some("lunar-oem")
        );
        // A name below acme's root namespace that no feature has is
        // still acme's.
        let parsed = BTreeMap::from([parsed_feature(
            "sched/x",
            "[relations]\nrequires = [\"acme/nope\"]\n",
        )]);
        let (tables, _) = Tables::new(&index, &parsed, &BTreeMap::new()).unwrap();
        let mut problems = Vec::new();
        let mut checker = Checker {
            tables: &tables,
            id: "sched/x",
            feature: &parsed["sched/x"],
            problems: &mut problems,
            seen: BTreeSet::new(),
        };
        checker.relations_to_oems();
        assert!(
            problems
                .iter()
                .any(|p| p.code == codes::E_OEM_LEAK && p.message.contains("acme/nope")),
            "{problems:?}"
        );
    }

    #[test]
    fn includes_across_repositories_need_the_vendor_they_reach() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[
            ("lunar-x", "oems/x", &["lunar", "acme"]),
            ("lunar-y", "oems/y", &["lunar"]),
        ]);
        crate::build::index::test_add_repository(
            &mut index,
            "acme",
            "acme",
            &[("acme-oem", "acme/oem", &["acme", "lunar-y"])],
        );
        let parsed = BTreeMap::from([
            parsed_feature(
                "acme/oem/inst",
                "[integrate.headers]\n\"include/acme/oem/a.h\" = \"include/a.h\"\n",
            ),
            parsed_feature("sched/a", ""),
            parsed_feature("oems/x/a", ""),
        ]);
        let (tables, _) = Tables::new(&index, &parsed, &BTreeMap::new()).unwrap();
        // A header of acme that no feature installs is its root vendor's.
        assert_eq!(tables.header_vendor("sched/a", "acme/b.h"), Some("acme"));
        assert_eq!(tables.header_vendor("oems/x/a", "acme/b.h"), None);
        assert_eq!(tables.header_vendor("acme/oem/z", "acme/b.h"), None);
        // Beside headers that acme-oem installs, it is acme-oem's.
        assert_eq!(
            tables.header_vendor("sched/a", "acme/oem/other.h"),
            Some("acme-oem")
        );
        assert_eq!(tables.header_vendor("acme/oem/z", "acme/oem/other.h"), None);
        // An installed header is judged by the features that install it.
        assert_eq!(tables.header_vendor("sched/a", "acme/oem/a.h"), None);
        // acme's features reach lunar's headers by the rule of lunar's.
        assert_eq!(
            tables.header_vendor("acme/drv/z", "lunar/y/h.h"),
            Some("lunar-y")
        );
        assert_eq!(tables.header_vendor("acme/oem/z", "lunar/y/h.h"), None);
        // The scan of a source reports the leak, and nothing with
        // `requires`.
        let leaks = |id: &str, text: &str| {
            let mut problems = Vec::new();
            let mut checker = Checker {
                tables: &tables,
                id,
                feature: &parsed[id],
                problems: &mut problems,
                seen: BTreeSet::new(),
            };
            checker.includes(&format!("{id}/a.c"), text);
            problems
                .iter()
                .filter(|p| p.code == codes::E_OEM_LEAK)
                .map(|p| p.message.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            leaks("sched/a", "#include <acme/b.h>\n"),
            [
                "#include <acme/b.h> is a header of vendor acme; vendor lunar does not require vendor acme"
            ]
        );
        assert_eq!(
            leaks("sched/a", "#include <acme/oem/a.h>\n"),
            [
                "#include names acme/oem/a.h, which acme/oem/inst of vendor acme-oem installs; vendor lunar does not require vendor acme-oem"
            ]
        );
        assert!(leaks("oems/x/a", "#include <acme/b.h>\n").is_empty());
    }

    #[test]
    fn foreign_follows_the_requires_of_the_vendors() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[
            ("lunar-acme", "oems/acme", &["lunar"]),
            ("lunar-beta", "beta", &[]),
        ]);
        let parsed = BTreeMap::new();
        let (tables, _) = Tables::new(&index, &parsed, &BTreeMap::new()).unwrap();
        assert_eq!(
            tables.foreign("sched/walt", "oems/acme/x"),
            Some("lunar-acme")
        );
        assert_eq!(tables.foreign("tests/x", "oems/acme/x"), Some("lunar-acme"));
        assert_eq!(tables.foreign("oems/acme/x", "sched/walt"), None);
        assert_eq!(tables.foreign("oems/acme/x", "oems/acme/y"), None);
        assert_eq!(tables.foreign("beta/x", "sched/walt"), Some("lunar"));
        assert_eq!(tables.prefix_vendor("LUNAR_ACME_X"), Some("lunar-acme"));
        assert_eq!(tables.prefix_vendor("LUNAR_X"), Some("lunar"));
        assert_eq!(tables.prefix_vendor("LUNAR_"), None);
        assert_eq!(tables.prefix_vendor("OTHER_X"), None);
        assert_eq!(
            tables.header_vendor("sched/walt", "lunar/acme/x.h"),
            Some("lunar-acme")
        );
        assert_eq!(tables.header_vendor("oems/acme/x", "lunar/acme/x.h"), None);
        assert_eq!(tables.header_vendor("sched/walt", "lunar/x.h"), None);
    }
}
