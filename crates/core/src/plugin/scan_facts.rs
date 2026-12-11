// SPDX-License-Identifier: Apache-2.0
//! The source facts of a scan unit beyond those of the source checks: what
//! lunar tells the plugin about a unit's Rust roots, the answer that
//! reports nothing, and why an answer does not match the copied sources.
//!
//! Each kind follows one listing rule ([`lunar_plugin_api::facts`]):
//! - every file, in the unit's order: `native_exports`, `header_refs`,
//!   `imports` and `provider_index` over the copied `.rs` files,
//!   `c_data_sites` over the copied `.c` files and `kernel_type_roots` over
//!   the copied `.rs` files without a hidden path component;
//! - sparse, in the unit's order: `modules`, `params`, `path_attrs`,
//!   `trace_decls`, `facade_uses` and `abi` over the copied `.rs` files,
//!   `hook_sites` over the copied `.rs`, `.c` and `.h` files, and the
//!   `unqualified` problems of `glue`;
//! - one entry per Rust root of the context, in its order: the roots of
//!   `native_exports` and `crates`, and of `glue` for the glue roots;
//! - feature-wide: `bindgen_uses` and `facade_table`.

use std::collections::BTreeSet;
use std::path::Path;

use lunar_plugin_api::scan::{
    AbiFacts, CDataFile, CDataSites, CrateFiles, ExportFile, ExportRoot, FacadeTable, FacadeUses,
    Fact, GlueScan, GlueScans, GlueSite, HeaderFile, HeaderRefs, HookSites, ImportFile, Imports,
    KernelTypeRoots, Names, NativeExports, OutputUses, Parsed, PathAttrs, ProviderFile,
    ProviderIndex, RootUses, RustCrates, RustModules, RustParams, ScanFacts, ScanRoot, ScanUnit,
    Stated, TraceDecls, TraceParse,
};

use crate::build::manifest::bindgen_names::HeaderNames;
use crate::build::manifest::derive::{self, Derivation};
use crate::build::manifest::modinfo::SourceFacts;
use crate::build::manifest::objects::BuildSpec;
use crate::kmi::{kernel_types, trace_gen};

/// The kinds of facts whose answer the plugin reads itself from the copy:
/// one it cannot read breaks the protocol (lunar copied what it reads).
pub const OWN_READ_KINDS: [&str; 17] = [
    "native_exports",
    "header_refs",
    "c_data_sites",
    "imports",
    "provider_index",
    "bindgen_uses",
    "kernel_type_roots",
    "modules",
    "params",
    "crates",
    "glue",
    "hook_sites",
    "abi",
    "path_attrs",
    "trace_decls",
    "facade_uses",
    "facade_table",
];

/// The build description of the feature `id` with the files `files` and
/// the `build.toml` text `build` (`None` without one), its objects derived
/// as the manifest check derives them; `None` when `build.toml` does not
/// parse, which the manifest check reports.
pub fn unit_spec(id: &str, files: &[String], build: Option<&str>) -> Option<BuildSpec> {
    let mut spec = BuildSpec::parse(build.unwrap_or("")).ok()?;
    // Object sources do not depend on module names, which only name the
    // objects, nor on the Rust runtime, which only gives flags.
    derive::build(
        id,
        files,
        &mut spec,
        build,
        &SourceFacts::default(),
        None,
        &mut Derivation::default(),
    );
    Some(spec)
}

/// The Rust roots of `spec`: every `.rs` source of each object and its
/// parts, in object order, each once where it first occurs, marked when it
/// is the Rust leaf of an object with glue; then the root of a
/// contributor's Rust entry, marked when the entry has glue.
pub fn rust_roots(spec: &BuildSpec) -> Vec<ScanRoot> {
    let mut roots: Vec<ScanRoot> = Vec::new();
    for object in spec.object.iter().map(|o| o.get_ref()) {
        let leaf = object.glue.then(|| object.rust_leaf()).flatten();
        for source in object.all_sources().filter(|s| s.ends_with(".rs")) {
            let glue = leaf == Some(source.as_str());
            match roots.iter_mut().find(|r| r.path == *source) {
                Some(root) => root.glue |= glue,
                None => roots.push(ScanRoot {
                    path: source.clone(),
                    glue,
                }),
            }
        }
    }
    if let Some(entry) = spec.contributed_rust() {
        roots.extend(entry.sources.iter().map(|source| ScanRoot {
            path: source.clone(),
            glue: entry.glue,
        }));
    }
    roots
}

/// The struct tags that the `[rust.bindgen]` of `spec` generates: the
/// kernel types of its golden `golden` (the bytes of
/// [`kernel_types::FILE`], `None` without one) and the types of the
/// headers it allowlists, read from the feature directory `dir`, sorted;
/// none when they cannot be read, which loading the feature reports.
pub fn bindgen_types(dir: &Path, spec: &BuildSpec, golden: Option<&[u8]>) -> Vec<String> {
    let Some(bindgen) = spec.rust.as_ref().and_then(|rust| rust.bindgen.as_ref()) else {
        return Vec::new();
    };
    let mut types = BTreeSet::new();
    if !bindgen.allowlist_file.is_empty() {
        let mut names = HeaderNames::default();
        match names.scan_dir(dir, &bindgen.allowlist_file) {
            Ok(unmatched) if unmatched.is_empty() => types.extend(names.types),
            _ => return Vec::new(),
        }
    }
    if let Some(golden) = golden {
        let Ok(text) = std::str::from_utf8(golden) else {
            return Vec::new();
        };
        let (lines, errors) = kernel_types::parse(text);
        if !errors.is_empty() {
            return Vec::new();
        }
        types.extend(lines.into_iter().map(|line| line.name));
    }
    types.into_iter().collect()
}

/// The kernel types that the golden `golden` (the bytes of
/// [`kernel_types::FILE`], `None` without one) lists, sorted, whether or
/// not the feature has `[rust.bindgen]`: the lines that parse, the text
/// read lossily.
pub fn kernel_types(golden: Option<&[u8]>) -> Vec<String> {
    let Some(golden) = golden else {
        return Vec::new();
    };
    let (lines, _) = kernel_types::parse(&String::from_utf8_lossy(golden));
    let types: BTreeSet<String> = lines.into_iter().map(|line| line.name).collect();
    types.into_iter().collect()
}

/// The copied files of `unit` whose extension is one of `extensions`, in
/// the unit's order.
fn copied<'a>(unit: &'a ScanUnit, extensions: &[&str]) -> Vec<&'a str> {
    unit.files
        .iter()
        .filter(|f| {
            Path::new(f)
                .extension()
                .is_some_and(|ext| extensions.iter().any(|e| ext == *e))
                && !unit.unread.contains(f)
        })
        .map(String::as_str)
        .collect()
}

/// The copied `.rs` files of `unit` without a path component that starts
/// with `.`.
fn visible_rust(unit: &ScanUnit) -> Vec<&str> {
    copied(unit, &["rs"])
        .into_iter()
        .filter(|f| !f.split('/').any(|part| part.starts_with('.')))
        .collect()
}

/// The facts of a unit in which nothing was found, over the files and
/// roots of `unit`, for the kinds of [`OWN_READ_KINDS`]; the source check
/// kinds are left out.
pub fn empty_facts(unit: &ScanUnit) -> ScanFacts {
    let rust = copied(unit, &["rs"]);
    ScanFacts {
        native_exports: Some(Fact::Complete {
            value: NativeExports {
                files: rust
                    .iter()
                    .map(|path| ExportFile {
                        path: path.to_string(),
                        ..ExportFile::default()
                    })
                    .collect(),
                roots: unit
                    .rust_roots
                    .iter()
                    .map(|root| ExportRoot {
                        root: root.path.clone(),
                        names: Names::default(),
                        exports: Vec::new(),
                    })
                    .collect(),
            },
        }),
        header_refs: Some(Fact::Complete {
            value: HeaderRefs {
                files: rust
                    .iter()
                    .map(|path| HeaderFile {
                        path: path.to_string(),
                        lists: Parsed::Ok { value: Vec::new() },
                    })
                    .collect(),
            },
        }),
        c_data_sites: Some(Fact::Complete {
            value: CDataSites {
                files: copied(unit, &["c"])
                    .into_iter()
                    .map(|path| CDataFile {
                        path: path.to_string(),
                        sites: Vec::new(),
                    })
                    .collect(),
            },
        }),
        imports: Some(Fact::Complete {
            value: Imports {
                files: rust
                    .iter()
                    .map(|path| ImportFile {
                        path: path.to_string(),
                        ..ImportFile::default()
                    })
                    .collect(),
            },
        }),
        provider_index: Some(Fact::Complete {
            value: ProviderIndex {
                files: rust
                    .iter()
                    .map(|path| ProviderFile {
                        path: path.to_string(),
                        ..ProviderFile::default()
                    })
                    .collect(),
            },
        }),
        bindgen_uses: Some(Fact::Complete {
            value: OutputUses::default(),
        }),
        kernel_type_roots: Some(Fact::Complete {
            value: KernelTypeRoots {
                files: visible_rust(unit)
                    .into_iter()
                    .map(|path| RootUses {
                        path: path.to_string(),
                        ..RootUses::default()
                    })
                    .collect(),
                ..KernelTypeRoots::default()
            },
        }),
        modules: Some(Fact::Complete {
            value: RustModules::default(),
        }),
        params: Some(Fact::Complete {
            value: RustParams::default(),
        }),
        crates: Some(Fact::Complete {
            value: RustCrates {
                roots: unit
                    .rust_roots
                    .iter()
                    .map(|root| CrateFiles {
                        root: root.path.clone(),
                        // A root that was read reaches itself.
                        files: rust
                            .iter()
                            .filter(|path| **path == root.path && !path.starts_with("patches/"))
                            .map(|path| path.to_string())
                            .collect(),
                    })
                    .collect(),
            },
        }),
        glue: Some(Fact::Complete {
            value: GlueScans {
                roots: unit
                    .rust_roots
                    .iter()
                    .filter(|root| root.glue)
                    .map(|root| GlueScan {
                        root: root.path.clone(),
                        ..GlueScan::default()
                    })
                    .collect(),
                unqualified: Vec::new(),
            },
        }),
        hook_sites: Some(Fact::Complete {
            value: HookSites::default(),
        }),
        abi: Some(Fact::Complete {
            value: AbiFacts::default(),
        }),
        path_attrs: Some(Fact::Complete {
            value: PathAttrs::default(),
        }),
        trace_decls: Some(Fact::Complete {
            value: TraceDecls::default(),
        }),
        facade_uses: Some(Fact::Complete {
            value: FacadeUses::default(),
        }),
        facade_table: Some(Fact::Complete {
            value: FacadeTable::default(),
        }),
        ..ScanFacts::default()
    }
}

/// The chain of each kind of fact of `facts` that is unreadable, by kind,
/// in the order of [`lunar_plugin_api::scan::FACT_KINDS`].
pub fn unreadable(facts: &ScanFacts) -> Vec<(&'static str, &[String])> {
    fn chain<'a, T>(
        kind: &'static str,
        fact: &'a Option<Fact<T>>,
    ) -> Option<(&'static str, &'a [String])> {
        match fact {
            Some(Fact::Unreadable { chain }) => Some((kind, chain.as_slice())),
            _ => None,
        }
    }
    [
        chain("unsafe_sites", &facts.unsafe_sites),
        chain("macro_style", &facts.macro_style),
        chain("raw_sites", &facts.raw_sites),
        chain("kernel_paths", &facts.kernel_paths),
        chain("public_kernel_paths", &facts.public_kernel_paths),
        chain("unstable_paths", &facts.unstable_paths),
        chain("core_ffi_paths", &facts.core_ffi_paths),
        chain("native_exports", &facts.native_exports),
        chain("header_refs", &facts.header_refs),
        chain("c_data_sites", &facts.c_data_sites),
        chain("imports", &facts.imports),
        chain("provider_index", &facts.provider_index),
        chain("bindgen_uses", &facts.bindgen_uses),
        chain("kernel_type_roots", &facts.kernel_type_roots),
        chain("modules", &facts.modules),
        chain("params", &facts.params),
        chain("crates", &facts.crates),
        chain("glue", &facts.glue),
        chain("hook_sites", &facts.hook_sites),
        chain("abi", &facts.abi),
        chain("path_attrs", &facts.path_attrs),
        chain("trace_decls", &facts.trace_decls),
        chain("facade_uses", &facts.facade_uses),
        chain("facade_table", &facts.facade_table),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Why the files `listed` of a kind do not follow its listing rule over
/// the files `files` (in the unit's order) that it may list: one that is
/// not among them, one listed twice or out of the unit's order, or, when
/// `every`, one of them left out. `what` names the files.
fn listing(listed: &[&str], files: &[&str], every: bool, what: &str) -> Option<String> {
    let mut last: Option<(usize, &str)> = None;
    for path in listed {
        let Some(at) = files.iter().position(|f| f == path) else {
            return Some(format!("it lists {path}, which is not {what} of the unit"));
        };
        if let Some((before, previous)) = last {
            if at == before {
                return Some(format!("it lists {path} twice"));
            }
            if at < before {
                return Some(format!(
                    "it lists {path} after {previous}, out of the unit's order"
                ));
            }
        }
        last = Some((at, path));
    }
    if every && let Some(left) = files.iter().find(|f| !listed.contains(f)) {
        return Some(format!("it leaves out {left}"));
    }
    None
}

/// Why the roots `listed` of a kind are not exactly `roots`, in order.
fn root_listing(listed: &[&str], roots: &[&str]) -> Option<String> {
    (listed != roots).then(|| {
        format!(
            "it lists the roots [{}], but the unit's are [{}]",
            listed.join(", "),
            roots.join(", ")
        )
    })
}

/// The first of `lines` that is 0, as why, in `path`.
fn zero_line(path: &str, lines: impl IntoIterator<Item = u32>) -> Option<String> {
    lines
        .into_iter()
        .any(|line| line == 0)
        .then(|| format!("a fact of {path} is at line 0; lines count from 1"))
}

/// Why a file `file` that a fact names is not one of `files`.
fn named(file: &str, files: &[&str], what: &str) -> Option<String> {
    (!files.contains(&file)).then(|| format!("it names {file}, which is not {what} of the unit"))
}

const RUST: &str = "a copied .rs file";

/// Why each kind of [`OWN_READ_KINDS`] that `facts` answers complete does
/// not match the copied sources and roots of `unit`.
pub fn problems(facts: &ScanFacts, unit: &ScanUnit) -> Vec<(&'static str, String)> {
    let rust = copied(unit, &["rs"]);
    let roots: Vec<&str> = unit.rust_roots.iter().map(|r| r.path.as_str()).collect();
    let glue_roots: Vec<&str> = unit
        .rust_roots
        .iter()
        .filter(|r| r.glue)
        .map(|r| r.path.as_str())
        .collect();
    let mut out = Vec::new();
    let mut add = |kind: &'static str, why: Option<String>| {
        if let Some(why) = why {
            out.push((kind, why));
        }
    };
    if let Some(Fact::Complete { value }) = &facts.native_exports {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        let listed_roots: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
        add(
            "native_exports",
            listing(&listed, &rust, true, RUST).or_else(|| root_listing(&listed_roots, &roots)),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.header_refs {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        let lines = |file: &HeaderFile| match &file.lists {
            Parsed::Ok { value } => value.iter().flatten().filter_map(|r| r.line).collect(),
            Parsed::Error { .. } => Vec::new(),
        };
        add(
            "header_refs",
            listing(&listed, &rust, true, RUST).or_else(|| {
                value
                    .files
                    .iter()
                    .find_map(|file| zero_line(&file.path, lines(file)))
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.c_data_sites {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "c_data_sites",
            listing(&listed, &copied(unit, &["c"]), true, "a copied .c file").or_else(|| {
                value
                    .files
                    .iter()
                    .find_map(|file| zero_line(&file.path, file.sites.iter().map(|s| s.line)))
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.imports {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "imports",
            listing(&listed, &rust, true, RUST).or_else(|| {
                value.files.iter().find_map(|file| {
                    let sites = file.imports.iter().map(|s| s.line);
                    zero_line(&file.path, file.bare_externs.iter().copied().chain(sites))
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.provider_index {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add("provider_index", listing(&listed, &rust, true, RUST));
    }
    if let Some(Fact::Complete { value }) = &facts.kernel_type_roots {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "kernel_type_roots",
            listing(
                &listed,
                &visible_rust(unit),
                true,
                "a copied .rs file outside hidden directories",
            ),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.modules {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "modules",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value.files.iter().find_map(|file| {
                    let stated = &file.stated;
                    let places: Vec<(&str, u32)> = [
                        stated.name.as_ref().map(place),
                        stated.license.as_ref().map(place),
                        stated.authors.as_ref().map(place),
                        stated.description.as_ref().map(place),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    places
                        .iter()
                        .find_map(|(f, _)| named(f, &rust, RUST))
                        .or_else(|| {
                            let name = file.lunar_name.as_ref().map(|n| n.line);
                            zero_line(&file.path, places.iter().map(|(_, line)| *line).chain(name))
                        })
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.params {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "params",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value.files.iter().find_map(|file| {
                    let lines = file
                        .blocks
                        .iter()
                        .chain(&file.nul_descriptions)
                        .copied()
                        .chain(file.declared.iter().map(|d| d.line));
                    zero_line(&file.path, lines)
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.crates {
        let listed_roots: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
        add(
            "crates",
            root_listing(&listed_roots, &roots).or_else(|| {
                value.roots.iter().find_map(|root| {
                    let files: Vec<&str> = root.files.iter().map(String::as_str).collect();
                    if let Some(why) = root_first(&root.root, &files, &rust) {
                        return Some(why);
                    }
                    let mut seen = BTreeSet::new();
                    files.iter().find_map(|f| {
                        named(f, &rust, RUST).or_else(|| {
                            (!seen.insert(*f)).then(|| format!("{} reaches {f} twice", root.root))
                        })
                    })
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.glue {
        let listed_roots: Vec<&str> = value.roots.iter().map(|r| r.root.as_str()).collect();
        let listed: Vec<&str> = value.unqualified.iter().map(|f| f.path.as_str()).collect();
        add(
            "glue",
            root_listing(&listed_roots, &glue_roots)
                .or_else(|| listing(&listed, &rust, false, RUST))
                .or_else(|| {
                    value
                        .roots
                        .iter()
                        .find_map(|scan| glue_problem(scan, &rust))
                })
                .or_else(|| {
                    value.unqualified.iter().find_map(|file| {
                        let lines = file.problems.iter().filter_map(|p| p.line);
                        zero_line(&file.path, lines)
                    })
                }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.hook_sites {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "hook_sites",
            listing(
                &listed,
                &copied(unit, &["rs", "c", "h"]),
                false,
                "a copied .rs, .c or .h file",
            )
            .or_else(|| {
                value
                    .files
                    .iter()
                    .find_map(|file| zero_line(&file.path, file.sites.iter().map(|s| s.line)))
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.abi {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "abi",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value.files.iter().find_map(|file| {
                    let lines = file
                        .nodes
                        .iter()
                        .map(|n| n.line)
                        .chain(file.ioctl_handler)
                        .chain(file.patterns.iter().map(|p| p.line));
                    zero_line(&file.path, lines)
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.path_attrs {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "path_attrs",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value
                    .files
                    .iter()
                    .find_map(|file| zero_line(&file.path, file.attrs.iter().map(|a| a.line)))
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.trace_decls {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "trace_decls",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value.files.iter().find_map(|file| match &file.parsed {
                    TraceParse::Error { chain } if chain.is_empty() => {
                        Some(format!("{} fails with an empty chain", file.path))
                    }
                    TraceParse::System { system } => {
                        trace_gen::system_problem(system).map(|why| format!("{}: {why}", file.path))
                    }
                    TraceParse::Error { .. } => None,
                })
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.facade_uses {
        let listed: Vec<&str> = value.files.iter().map(|f| f.path.as_str()).collect();
        add(
            "facade_uses",
            listing(&listed, &rust, false, RUST).or_else(|| {
                value
                    .files
                    .iter()
                    .find_map(|file| zero_line(&file.path, file.uses.iter().map(|u| u.line)))
            }),
        );
    }
    if let Some(Fact::Complete { value }) = &facts.facade_table {
        add(
            "facade_table",
            value.items.iter().find_map(|item| {
                named(&item.file, &rust, RUST).or_else(|| zero_line(&item.file, [item.line]))
            }),
        );
    }
    out
}

/// The file and line of a stated value.
fn place<T>(stated: &Stated<T>) -> (&str, u32) {
    (stated.file.as_str(), stated.line)
}

/// Why the glue scan `scan` names a file that is not among `rust` or a
/// line 0.
/// Why the files `files` that the crate root `root` reaches break the
/// rules: the reader visits a root it can read first, and reaches nothing
/// from a root that was not copied, not read or below `patches/`.
fn root_first(root: &str, files: &[&str], rust: &[&str]) -> Option<String> {
    let readable = rust.contains(&root) && !root.starts_with("patches/");
    match files.first() {
        None if readable => Some(format!("{root} reaches nothing, not even itself")),
        Some(first) if !readable => Some(format!(
            "{root} is not a copied .rs file outside patches/ that was read, but it reaches {first}"
        )),
        Some(first) if *first != root => Some(format!("{root} reaches {first} before itself")),
        _ => None,
    }
}

fn glue_problem(scan: &GlueScan, rust: &[&str]) -> Option<String> {
    let sites: Vec<&GlueSite> = scan
        .definitions
        .values()
        .chain(scan.traces.values())
        .flatten()
        .chain(scan.bridges.iter().map(|b| &b.site))
        .chain(scan.callbacks.iter().map(|c| &c.site))
        .chain(scan.indirect.iter().map(|i| &i.site))
        .chain(scan.storage.iter().map(|s| &s.site))
        .collect();
    sites
        .iter()
        .find_map(|site| {
            named(&site.file, rust, RUST).or_else(|| zero_line(&site.file, [site.line]))
        })
        .or_else(|| {
            scan.problems.iter().find_map(|problem| {
                named(&problem.file, rust, RUST).or_else(|| zero_line(&problem.file, problem.line))
            })
        })
}

#[cfg(test)]
#[path = "scan_facts_tests.rs"]
mod tests;
