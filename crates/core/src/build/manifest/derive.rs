// SPDX-License-Identifier: Apache-2.0
//! The values of a v2 feature's definition that are derived from its
//! directory, its sources or another field instead of being written, and
//! the defaults of the keys most features write alike. A key left out takes
//! the derived or default value; written with the same value it is
//! `W-REDUNDANT`; written with another value it is `E-DERIVED`, except for
//! the keys that may override what is derived (object names) and the
//! defaults, which any value overrides. The Kconfig symbols of the options
//! are always derived; `symbol` is not a key. `lunar explain`
//! shows each value with where it comes from.

use lunar_plugin_api::scan::RustModules;
use serde::Serialize;
use toml::{Spanned, Value};

use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{BUILD_FILE, CONFIG_FILE, README_FILE};
use crate::build::manifest::manifest::{Manifest, Param, ParamType, ParamTypeExt};
use crate::build::manifest::modinfo::{self, SourceFacts};
use crate::build::manifest::objects::{
    BINDINGS_HEADER, BuildSpec, GlueEntry, Object, ObjectGlueExt, RUST_ROOT, bindings_headers,
    ffi_dirs, prototype_name,
};
use crate::build::manifest::options::{ConfigOption, Options, enable_type};
use crate::build::manifest::params::Declared;
use crate::build::problem::{Problem, codes, line_of};
use crate::build::rust_runtime::Runtime;
use crate::config::FeatureMode;

use super::readme;

/// Where the value of a key comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// Derived; the key is not written.
    Derived,
    /// The default; the key is not written.
    Default,
    /// Written, with a value other than the derived or default one.
    Override,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Derived => "derived",
            Origin::Default => "default",
            Origin::Override => "override",
        }
    }
}

/// What a derived or default value comes from: a file (and line) of the
/// feature, or a rule of the format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Source {
    File {
        file: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
    },
    Rule {
        rule: String,
    },
}

impl Source {
    pub(super) fn file(file: impl Into<String>, line: Option<usize>) -> Self {
        Source::File {
            file: file.into(),
            line,
        }
    }

    pub(super) fn rule(rule: impl Into<String>) -> Self {
        Source::Rule { rule: rule.into() }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::File {
                file,
                line: Some(line),
            } => write!(f, "{file}:{line}"),
            Source::File { file, line: None } => f.write_str(file),
            Source::Rule { rule } => f.write_str(rule),
        }
    }
}

/// One derived, default or overriding value of a feature's definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Field {
    /// The key as `explain` names it: `enable.type`, `params.<name>.perm`,
    /// `relations.requires`, `object`.
    pub key: String,
    /// The value in effect.
    pub value: String,
    pub origin: Origin,
    /// The derived or default value that a written one overrides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived: Option<String>,
    pub from: Source,
    /// The definition file that would hold the key.
    #[serde(skip)]
    pub file: &'static str,
}

/// The directories below a feature that hold no module of their own.
const NOT_MODULE_DIRS: &[&str] = &["ffi", "common", "abi", "include", "patches", "contrib"];

/// Whether the feature with these files has Rust sources (outside
/// `patches/`).
pub fn has_rust(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|p| p.ends_with(".rs") && !p.starts_with("patches/"))
}

/// Whether `path` lies below the directory `dir` (both relative to the feature).
fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The paths that a derived object leaves out (`flags.not_built`,
/// `flags.generated` and the `[[subdir]]` directories of `build`).
fn not_derived(build: &BuildSpec) -> Vec<String> {
    build
        .flags
        .not_built
        .iter()
        .chain(&build.flags.generated)
        .chain(build.subdir.iter().map(|s| &s.get_ref().path))
        .map(|path| path.trim_end_matches('/').to_string())
        .collect()
}

/// The last segment of a feature ID: the name of its directory.
fn dir_name(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// An object built when the feature is enabled from `sources`.
fn plain_object(name: &str, sources: Vec<String>) -> Object {
    Object {
        name: name.to_string(),
        sources,
        when: "enable".to_string(),
        cflags: Vec::new(),
        local_include_dirs: Vec::new(),
        modinfo: None,
        modinfo_into: None,
        stated: Default::default(),
        branches: None,
        symbol_prefix: None,
        glue: false,
        derived_glue: None,
        part: Vec::new(),
    }
}

/// The module directories of a feature: `<module>/main.rs` (Rust) or
/// `<module>/<module>.c` (C) directly below it, outside [`NOT_MODULE_DIRS`],
/// by name, with their root source. `Err` names a directory with both
/// entry candidates, whose root source cannot be derived.
fn module_dirs(paths: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut found = Vec::new();
    for path in paths {
        let Some((dir, file)) = path.split_once('/') else {
            continue;
        };
        if file.contains('/') || NOT_MODULE_DIRS.contains(&dir) {
            continue;
        }
        if file == RUST_ROOT || file == format!("{dir}.c") {
            found.push((dir.to_string(), path.clone()));
        }
    }
    found.sort();
    if let Some(pair) = found.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(format!(
            "both {} and {} are in module directory {}, so its object's source cannot be derived",
            pair[0].1, pair[1].1, pair[0].0
        ));
    }
    Ok(found)
}

/// The objects derived from the files of feature `id`: one object named after
/// the feature directory, from `main.rs` or `<dir>.c` at the feature root (a
/// `main.rs` whose lunar module macro has a literal `name:` names it, as
/// `facts` holds it);
/// otherwise one per module directory, named after it, in the order of
/// `modules` (name order without it); none for a feature without either
/// (patches, headers or `contribute` only). `Err` names why nothing can be
/// derived and `object` must be written.
pub fn objects(
    id: &str,
    paths: &[String],
    modules: &[String],
    facts: &SourceFacts,
    excluded: &[String],
) -> Result<Vec<Object>, String> {
    let dir = dir_name(id);
    // A file left out of derived objects is no root and makes no module directory.
    let kept: Vec<String> = paths
        .iter()
        .filter(|p| !excluded.iter().any(|e| *p == e || under(p, e)))
        .cloned()
        .collect();
    let paths = kept.as_slice();
    // The root source; after a Rust root, the other `.c` and `.S` files below
    // `prefix` (the module directory, or the whole feature for its root object)
    // in path order. A C root stays alone: a composite object may not contain
    // the C file of its own name.
    let sources = |root: &str, prefix: &str| -> Vec<String> {
        let mut sources = vec![root.to_string()];
        if root.rsplit('/').next() != Some(RUST_ROOT) {
            return sources;
        }
        sources.extend(
            paths
                .iter()
                .filter(|p| {
                    p.as_str() != root
                        && (p.ends_with(".c") || p.ends_with(".S"))
                        && p.starts_with(prefix)
                        && !["patches", "contrib"].iter().any(|d| under(p, d))
                })
                .cloned(),
        );
        sources
    };
    let has = |path: &str| paths.iter().any(|p| p == path);
    let c_root = format!("{dir}.c");
    let roots: Vec<&str> = [RUST_ROOT, c_root.as_str()]
        .into_iter()
        .filter(|root| has(root))
        .collect();
    let dirs = module_dirs(paths)?;
    match (roots.as_slice(), dirs.is_empty()) {
        ([_, _], _) => Err(format!(
            "both {RUST_ROOT} and {c_root} are at the feature root, so the object's source cannot be derived"
        )),
        ([root], true) => {
            if !modules.is_empty() {
                return Err("modules orders module directories; this feature builds one object from its root".to_string());
            }
            let name = match facts.module_names.get(*root) {
                Some((name, _)) if *root == RUST_ROOT => name.as_str(),
                _ => dir,
            };
            Ok(vec![plain_object(name, sources(root, ""))])
        }
        ([root], false) => Err(format!(
            "{root} is at the feature root and module directories ({}) are below it, so the objects cannot be derived",
            dirs.iter()
                .map(|(d, _)| d.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        (_, false) => {
            let names: Vec<&str> = dirs.iter().map(|(d, _)| d.as_str()).collect();
            let order: Vec<&str> = if modules.is_empty() {
                names.clone()
            } else {
                let mut sorted: Vec<&str> = modules.iter().map(String::as_str).collect();
                sorted.sort_unstable();
                if sorted != names {
                    return Err(format!(
                        "modules lists {}, but the module directories are {}",
                        modules.join(", "),
                        names.join(", ")
                    ));
                }
                modules.iter().map(String::as_str).collect()
            };
            Ok(order
                .into_iter()
                .map(|name| {
                    let (_, root) = dirs.iter().find(|(d, _)| d == name).expect("listed");
                    plain_object(name, sources(root, &format!("{name}/")))
                })
                .collect())
        }
        ([], true) => {
            if !modules.is_empty() {
                return Err(
                    "modules orders module directories, and the feature has none".to_string(),
                );
            }
            Ok(Vec::new())
        }
        _ => unreachable!("at most two roots"),
    }
}

/// A short description of an object list for `explain`: each object as
/// `<name> (<sources>)`.
fn describe_objects<'a>(objects: impl Iterator<Item = &'a Object>) -> String {
    objects
        .map(|o| format!("{} ({})", o.name, o.sources.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

/// What deriving a feature's definition found: the fields for `explain`
/// and the `W-REDUNDANT`, `E-DERIVED` and `E-LAYOUT` problems.
#[derive(Debug, Clone, Default)]
pub struct Derivation {
    pub fields: Vec<Field>,
    pub problems: Vec<Problem>,
}

impl Derivation {
    pub(super) fn redundant(
        &mut self,
        id: &str,
        file: &str,
        line: Option<usize>,
        key: &str,
        from: &Source,
    ) {
        self.redundant_then(id, file, line, key, from, "");
    }

    /// [`Self::redundant`] with `then` (what else to do) after "remove it".
    fn redundant_then(
        &mut self,
        id: &str,
        file: &str,
        line: Option<usize>,
        key: &str,
        from: &Source,
        then: &str,
    ) {
        self.problems.push(
            Problem::new(
                codes::W_REDUNDANT,
                Some(id),
                format!("{id}/{file}"),
                format!("`{key}` is the value derived from {from}; remove it{then}"),
            )
            .at_line(line),
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the feature, the file and line, the key, both values and the origin go into the message"
    )]
    pub(super) fn conflict(
        &mut self,
        id: &str,
        file: &str,
        line: Option<usize>,
        key: &str,
        written: &str,
        derived: &str,
        from: &Source,
    ) {
        self.problems.push(
            Problem::new(
                codes::E_DERIVED,
                Some(id),
                format!("{id}/{file}"),
                format!("`{key}` is {written}, but {from} gives {derived}; remove it to take {derived}, or change the source"),
            )
            .at_line(line),
        );
    }
}

/// The key at `path` (a table key, an inline table key or an array of
/// tables, through tables and inline tables) of the TOML document `text`,
/// with its value, located by the parsed spans; `None` when `text` does not
/// parse or has no such key.
fn locate<T>(
    text: &str,
    path: &[&str],
    found: impl FnOnce(std::ops::Range<usize>, &toml::de::DeValue<'_>) -> Option<T>,
) -> Option<T> {
    let root = toml::de::DeTable::parse(text).ok()?;
    let (last, parents) = path.split_last()?;
    let mut table = root.get_ref();
    for key in parents {
        table = table.get(*key)?.get_ref().as_table()?;
    }
    let (key, value) = table.get_key_value(*last)?;
    found(key.span(), value.get_ref())
}

/// The 1-based line of the key at `path` of `text` (see [`locate`]): of
/// the key itself, or of the first `[[key]]` header of an array of tables.
pub fn key_line(text: &str, path: &[&str]) -> Option<usize> {
    locate(text, path, |span, _| Some(line_of(text, span.start)))
}

/// The 1-based line of the string `item` in the array at `path` of `text`.
pub fn element_line(text: &str, path: &[&str], item: &str) -> Option<usize> {
    locate(text, path, |_, value| {
        value
            .as_array()?
            .iter()
            .find(|element| element.get_ref().as_str() == Some(item))
            .map(|element| line_of(text, element.span().start))
    })
}

/// Derive the enable help and report redundant dependencies in config.toml.
pub(super) fn config(
    id: &str,
    options: &mut Options,
    paragraph: Option<&str>,
    text: &str,
    out: &mut Derivation,
) {
    let has_enable = options.get("enable").is_some();
    for option in &mut options.list {
        if option.key == "enable" {
            resolve(
                id,
                CONFIG_FILE,
                "enable.description",
                &mut option.spec.description,
                paragraph.map(readme::help),
                &Source::rule(format!("first paragraph of {README_FILE}")),
                key_line(text, &["enable", "description"]),
                out,
                |_, _| false,
                |value| value.clone(),
            );
        } else if has_enable
            && let Some(depends) = &option.spec.depends
            && depends.all.iter().any(|item| item == "enable")
        {
            let from = Source::rule("every sub-option depends on enable");
            let key = &option.key;
            if depends.all.iter().all(|item| item == "enable")
                && depends.any.is_empty()
                && depends.not.is_empty()
                && depends.expr.is_none()
            {
                out.redundant(
                    id,
                    CONFIG_FILE,
                    key_line(text, &[key, "depends"]),
                    &format!("{key}.depends"),
                    &from,
                );
            } else {
                let lines = locate(text, &[key, "depends", "all"], |_, value| {
                    Some(
                        value
                            .as_array()?
                            .iter()
                            .filter(|item| item.get_ref().as_str() == Some("enable"))
                            .map(|item| line_of(text, item.span().start))
                            .collect::<Vec<_>>(),
                    )
                })
                .unwrap_or_default();
                for line in lines {
                    out.redundant(
                        id,
                        CONFIG_FILE,
                        Some(line),
                        &format!("{key}.depends.all: enable"),
                        &from,
                    );
                }
            }
        }
    }
}

/// Derives the enable option's type and title of a parsed `config.toml`
/// ([`crate::build::manifest::options::EnableDefaults`] filled them in) and
/// reports a written value that equals what is derived. The enable symbol
/// is always derived.
pub fn enable(id: &str, options: &Options, manifest: &Manifest, text: &str, out: &mut Derivation) {
    let Some(option) = options.get("enable") else {
        return;
    };
    enable_kind(id, option, &manifest.support.modes, text, out);
    let line = |key| key_line(text, &["enable", key]);
    let from = Source::file(MANIFEST_FILE, None);
    let name = &manifest.name;
    match (&option.spec.title, option.written_title) {
        (Some(title), true) if title == name => {
            out.redundant(
                id,
                CONFIG_FILE,
                line("title"),
                "enable.title",
                &Source::rule("name of manifest.toml"),
            );
            out.fields.push(field(
                "enable.title",
                title,
                Origin::Default,
                None,
                from,
                CONFIG_FILE,
            ));
        }
        (Some(title), true) => out.fields.push(field(
            "enable.title",
            title,
            Origin::Override,
            Some(name.clone()),
            from,
            CONFIG_FILE,
        )),
        (Some(title), false) => {
            out.fields.push(field(
                "enable.title",
                title,
                Origin::Default,
                None,
                from,
                CONFIG_FILE,
            ));
        }
        (None, _) => {}
    }
    out.fields.push(field(
        "enable.symbol",
        &option.symbol,
        Origin::Derived,
        None,
        Source::rule("vendor id and feature ID"),
        CONFIG_FILE,
    ));
}

fn enable_kind(
    id: &str,
    option: &ConfigOption,
    modes: &[FeatureMode],
    text: &str,
    out: &mut Derivation,
) {
    let derived = enable_type(modes).as_str();
    let from = Source::rule("support.modes of manifest.toml");
    let written = option.spec.kind.as_str();
    if !option.written_kind {
        out.fields.push(field(
            "enable.type",
            derived,
            Origin::Derived,
            None,
            from,
            CONFIG_FILE,
        ));
        return;
    }
    let line = key_line(text, &["enable", "type"]);
    if written == derived {
        out.redundant(id, CONFIG_FILE, line, "enable.type", &from);
        out.fields.push(field(
            "enable.type",
            written,
            Origin::Derived,
            None,
            from,
            CONFIG_FILE,
        ));
    } else {
        out.conflict(
            id,
            CONFIG_FILE,
            line,
            "enable.type",
            written,
            derived,
            &from,
        );
    }
}

pub(super) fn field(
    key: &str,
    value: &str,
    origin: Origin,
    derived: Option<String>,
    from: Source,
    file: &'static str,
) -> Field {
    Field {
        key: key.to_string(),
        value: value.to_string(),
        origin,
        derived,
        from,
        file,
    }
}

/// Derives `relations.requires` from what must hold: the provider of the
/// Rust runtime `runtime`, first, for a feature with Rust sources (other
/// than the provider); then, in ID order, every feature that a
/// `lunar::import!` of its Rust sources imports from (not `stock`, not
/// itself, as `facts` holds them), every feature whose runtime facade its
/// Rust sources use without a `cfg` (as `facts` holds them), the
/// `contribute` host of `build`, and the runtime's `ext_feature` for a
/// feature with `[ext]`. Without a runtime neither the provider nor the
/// extension feature is derived. A feature written in `optional` or
/// `corequires` is left there. A written entry that is derived is
/// reported and takes the derived place.
#[expect(
    clippy::too_many_arguments,
    reason = "the inputs of one derivation, each a different part of the feature"
)]
pub fn requires(
    id: &str,
    paths: &[String],
    manifest: &mut Manifest,
    build: Option<&BuildSpec>,
    facts: &SourceFacts,
    runtime: Option<&Runtime>,
    text: Option<&str>,
    out: &mut Derivation,
) {
    let line =
        |item: &str| text.and_then(|text| element_line(text, &["relations", "requires"], item));
    let provider = runtime.map(|runtime| runtime.feature.as_str());
    if let Some(provider) = provider
        && id != provider
        && has_rust(paths)
    {
        let from = Source::rule("Rust sources of the feature");
        let requires = &mut manifest.relations.requires;
        // Written anywhere, it takes the derived first place, so that removing it
        // as reported changes nothing.
        if let Some(written) = requires.iter().position(|r| r == provider) {
            out.redundant(
                id,
                MANIFEST_FILE,
                line(provider),
                "relations.requires",
                &from,
            );
            requires.remove(written);
        }
        requires.insert(0, provider.to_string());
        out.fields.push(field(
            "relations.requires",
            provider,
            Origin::Derived,
            None,
            from,
            MANIFEST_FILE,
        ));
    }
    let mut derived: std::collections::BTreeMap<&str, Source> = facts
        .imports
        .iter()
        .map(|(provider, (file, line))| {
            (provider.as_str(), Source::file(file.clone(), Some(*line)))
        })
        .collect();
    for (provider, (file, line)) in &facts.facades {
        derived
            .entry(provider.as_str())
            .or_insert_with(|| Source::file(file.clone(), Some(*line)));
    }
    if let Some(host) = build.and_then(BuildSpec::host) {
        derived.insert(
            host,
            Source::rule(format!("contribute.host of {BUILD_FILE}")),
        );
    }
    if let Some(runtime) = runtime
        && manifest.ext.is_some()
    {
        derived.insert(
            runtime.declared.ext_feature.as_str(),
            Source::rule(format!("[ext] of {MANIFEST_FILE}")),
        );
    }
    let relations = &manifest.relations;
    derived.retain(|target, _| {
        *target != id
            && Some(*target) != provider
            && !relations.optional.iter().any(|r| r == target)
            && !relations.corequires.iter().any(|r| r == target)
    });
    let requires = &mut manifest.relations.requires;
    let mut at = provider
        .and_then(|provider| requires.iter().position(|r| r == provider))
        .map_or(0, |i| i + 1);
    for (target, from) in derived {
        if let Some(written) = requires.iter().position(|r| r == target) {
            out.redundant_then(
                id,
                MANIFEST_FILE,
                line(target),
                &format!("relations.requires: {target}"),
                &from,
                "",
            );
            requires.remove(written);
            if written < at {
                at -= 1;
            }
        }
        requires.insert(at, target.to_string());
        at += 1;
        out.fields.push(field(
            "relations.requires",
            target,
            Origin::Derived,
            None,
            from,
            MANIFEST_FILE,
        ));
    }
}

/// Derives the objects of a feature whose `build.toml` writes none, and
/// reports a written object list that equals the derived one. Sets
/// [`BuildSpec::links`], [`BuildSpec::ctypes_prefix`] from the Rust
/// runtime `runtime` and [`BuildSpec::ffi_dirs`].
pub fn build(
    id: &str,
    paths: &[String],
    build: &mut BuildSpec,
    text: Option<&str>,
    facts: &SourceFacts,
    runtime: Option<&Runtime>,
    out: &mut Derivation,
) {
    build.links = match runtime {
        Some(runtime) if !runtime.is_provider(id) && has_rust(paths) => runtime.crates().to_vec(),
        _ => Vec::new(),
    };
    build.ctypes_prefix = runtime.map(|runtime| runtime.declared.ctypes_prefix.clone());
    build.ffi_dirs = ffi_dirs(paths.iter().map(String::as_str));
    // A contributor runs no bindgen; the check reports its bindgen input.
    if build.contribute.is_empty() {
        bindgen_header(id, paths, build, text, out);
    }
    // A root main.rs named by its module macro names the root object.
    let module_name = facts
        .module_names
        .get(RUST_ROOT)
        .filter(|_| paths.iter().any(|p| p == RUST_ROOT));
    let from = match module_name.filter(|(name, _)| name != dir_name(id)) {
        Some((_, line)) => Source::rule(format!(
            "feature directory and the module name of {RUST_ROOT}:{line}"
        )),
        None => Source::rule("feature directory"),
    };
    let line = |key| text.and_then(|text| key_line(text, &[key]));
    if build.object.is_empty() {
        build.derived_objects = true;
        if !build.contribute.is_empty() {
            if !build.modules.is_empty() {
                out.problems.push(
                    Problem::new(codes::E_LAYOUT, Some(id), format!("{id}/{BUILD_FILE}"), "modules orders module directories; a feature with contribute builds no object of its own".to_string())
                        .at_line(line("modules")),
                );
            }
            return;
        }
        match objects(id, paths, &build.modules, facts, &not_derived(build)) {
            Ok(derived) => {
                if !derived.is_empty() {
                    out.fields.push(field(
                        "object",
                        &describe_objects(derived.iter()),
                        Origin::Derived,
                        None,
                        from,
                        BUILD_FILE,
                    ));
                }
                build.object = derived
                    .into_iter()
                    .map(|object| Spanned::new(0..0, object))
                    .collect();
            }
            Err(why) => out.problems.push(
                Problem::new(
                    codes::E_LAYOUT,
                    Some(id),
                    format!("{id}/{BUILD_FILE}"),
                    format!("{why}; write object in build.toml"),
                )
                .at_line(line("modules")),
            ),
        }
        return;
    }
    let written: Vec<&Object> = build.object.iter().map(Spanned::get_ref).collect();
    if !build.modules.is_empty() {
        out.problems.push(
            Problem::new(
                codes::E_LAYOUT,
                Some(id),
                format!("{id}/{BUILD_FILE}"),
                "modules orders derived module directories; with object written, order the objects instead".to_string(),
            )
            .at_line(line("modules")),
        );
    }
    // The module name of a Rust root is the object name: the `.ko` name, the
    // prefix of its parameters and of its log lines. Whatever else the written
    // object sets.
    if let Some((module, _)) = module_name
        && let Some(written) = written
            .iter()
            .find(|w| w.name != *module && w.sources.iter().any(|s| s == RUST_ROOT))
    {
        out.conflict(
            id,
            BUILD_FILE,
            line("object"),
            "object name",
            &written.name,
            module,
            &Source::rule(format!("the module name of {RUST_ROOT}")),
        );
        return;
    }
    let names: Vec<String> = written.iter().map(|o| o.name.clone()).collect();
    let value = describe_objects(written.iter().copied());
    let Ok(derived) = objects(id, paths, &[], facts, &not_derived(build)) else {
        return;
    };
    // Each written object is matched to the derived object of the same
    // sources, whatever its name; the written order is then the order of
    // those module directories. More sources, glue, flags or a missing
    // object make the written list one that is not derived at all.
    let matched: Option<Vec<&Object>> = written
        .iter()
        .map(|w| {
            derived
                .iter()
                .find(|d| d.sources == w.sources && *d == &renamed(w, &d.name))
        })
        .collect();
    let Some(matched) = matched else {
        return;
    };
    let dirs: Vec<String> = matched.iter().map(|d| d.name.clone()).collect();
    let mut sorted = dirs.clone();
    sorted.sort();
    sorted.dedup();
    if derived.is_empty() || derived.len() != written.len() || sorted.len() != dirs.len() {
        return;
    }
    if names == dirs {
        let then = if sorted == names {
            String::new()
        } else {
            format!(
                " and write modules = [{}] for this order",
                names
                    .iter()
                    .map(|n| format!("{n:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        out.redundant_then(id, BUILD_FILE, line("object"), "object", &from, &then);
        out.fields.push(field(
            "object",
            &value,
            Origin::Derived,
            None,
            from,
            BUILD_FILE,
        ));
    } else {
        // The same sources under other names: the object names override
        // the directory names.
        out.fields.push(field(
            "object",
            &value,
            Origin::Override,
            Some(describe_objects(matched.into_iter())),
            from,
            BUILD_FILE,
        ));
    }
}

/// The variables and functions that `[rust.bindgen]` allowlists for what the
/// Rust sources take from the bindgen output (`uses`, [`crate::kmi::kernel_types::output_uses`]):
/// every name taken but one of `excluded` (the names of the `allowlist_file`
/// headers and the C functions of the object glue), a type of `types` (the
/// kernel types golden and the types the feature's headers declare), an enum
/// constant of one of them (`<type>_<CONSTANT>`), a name the Rust sources define or
/// use where a type stands. A name the sources call is a function; any other
/// name is allowlisted as both, since a variable and a function pointer cannot be told apart
/// and bindgen generates only what the header declares. Sets
/// [`FeatureBindings::derived`](crate::build::manifest::objects::FeatureBindings::derived)
/// and reports a written name that is derived; a written name that is not
/// derived stays (a glob import or a name a macro builds cannot be followed).
pub(crate) fn bindgen(
    id: &str,
    bindgen: &mut crate::build::manifest::objects::FeatureBindings,
    uses: &crate::kmi::kernel_types::OutputUses,
    excluded: &std::collections::BTreeSet<String>,
    types: &std::collections::BTreeSet<String>,
    text: Option<&str>,
    out: &mut Derivation,
) {
    let mut vars = Vec::new();
    let mut functions = Vec::new();
    for (name, &called) in &uses.names {
        let skip = excluded.contains(name)
            || types.contains(name)
            || uses.defined.contains(name)
            || uses.modules.contains(name)
            || uses.types.contains(name)
            || crate::kmi::kernel_types::constant_prefix(name).is_some_and(|t| types.contains(t))
            || !crate::kmi::kernel_types::is_identifier(name);
        if skip {
            continue;
        }
        functions.push(name.clone());
        if !called {
            vars.push(name.clone());
        }
    }
    let from = Source::rule("Rust uses of the bindgen output");
    for (key, written, derived) in [
        ("vars", &bindgen.vars, &vars),
        ("functions", &bindgen.functions, &functions),
    ] {
        for name in written {
            if derived.contains(name) {
                let line =
                    text.and_then(|text| element_line(text, &["rust", "bindgen", key], name));
                out.redundant(
                    id,
                    BUILD_FILE,
                    line,
                    &format!("rust.bindgen.{key}: {name}"),
                    &from,
                );
            }
        }
    }
    for (key, names) in [("vars", &vars), ("functions", &functions)] {
        if !names.is_empty() {
            out.fields.push(field(
                &format!("rust.bindgen.{key}"),
                &names.join(", "),
                Origin::Derived,
                None,
                from.clone(),
                BUILD_FILE,
            ));
        }
    }
    bindgen.derived = crate::build::manifest::bindgen_names::HeaderNames {
        types: Vec::new(),
        vars,
        functions,
    };
}

/// Derives the bindgen input of a feature with Rust sources: its one
/// [`BINDINGS_HEADER`] (outside `patches/`), which runs bindgen without a
/// `[rust.bindgen]` table. A written `header` equal to it is `W-REDUNDANT`,
/// another one `E-DERIVED`, and so is a written `header` of a feature without
/// the file; two such files, or a `[rust.bindgen]` with neither, are
/// `E-LAYOUT`.
fn bindgen_header(
    id: &str,
    paths: &[String],
    build: &mut BuildSpec,
    text: Option<&str>,
    out: &mut Derivation,
) {
    let found = bindings_headers(paths.iter().map(String::as_str));
    let line = text.and_then(|text| key_line(text, &["rust", "bindgen", "header"]));
    let layout = |message: String, line: Option<usize>| {
        Problem::new(
            codes::E_LAYOUT,
            Some(id),
            format!("{id}/{BUILD_FILE}"),
            message,
        )
        .at_line(line)
    };
    let derived = match found.as_slice() {
        [_, _, ..] => {
            out.problems.push(layout(
                format!(
                    "{} are each a bindgen input {BINDINGS_HEADER}; a feature has one, in the FFI boundary that includes ffi_bindings.rs",
                    found.join(", ")
                ),
                line,
            ));
            return;
        }
        [header] if has_rust(paths) => *header,
        _ => {
            let Some(bindgen) = build.rust.as_ref().and_then(|rust| rust.bindgen.as_ref()) else {
                return;
            };
            let line = line.or_else(|| text.and_then(|text| key_line(text, &["rust", "bindgen"])));
            if bindgen.header.is_empty() {
                out.problems.push(layout(
                    format!("[rust.bindgen] has no input; add {BINDINGS_HEADER} in the FFI boundary that includes ffi_bindings.rs"),
                    line,
                ));
            } else {
                out.problems.push(
                    Problem::new(
                        codes::E_DERIVED,
                        Some(id),
                        format!("{id}/{BUILD_FILE}"),
                        format!(
                            "`rust.bindgen.header` is {}, but the bindgen input is the feature's {BINDINGS_HEADER}, which it does not have; move the header to {BINDINGS_HEADER} in the FFI boundary that includes ffi_bindings.rs (or add one there that includes it) and remove the key",
                            bindgen.header
                        ),
                    )
                    .at_line(line),
                );
            }
            return;
        }
    };
    let from = Source::rule(format!("the feature's {BINDINGS_HEADER}"));
    let bindgen = build
        .rust
        .get_or_insert_with(Default::default)
        .bindgen
        .get_or_insert_with(Default::default);
    if bindgen.header.is_empty() || bindgen.header == derived {
        if !bindgen.header.is_empty() {
            out.redundant(id, BUILD_FILE, line, "rust.bindgen.header", &from);
        }
        out.fields.push(field(
            "rust.bindgen.header",
            derived,
            Origin::Derived,
            None,
            from,
            BUILD_FILE,
        ));
        bindgen.header = derived.to_string();
    } else {
        out.conflict(
            id,
            BUILD_FILE,
            line,
            "rust.bindgen.header",
            &bindgen.header,
            derived,
            &from,
        );
    }
}

/// `object` named `name`.
fn renamed(object: &Object, name: &str) -> Object {
    Object {
        name: name.to_string(),
        ..object.clone()
    }
}

/// One parameter declaration of a feature's sources: the file, the object
/// that compiles it (`None` for a file no object compiles), and what it
/// declares.
pub type ParamDeclaration = (String, Option<String>, Declared);

/// Adds implicit `[params]` entries and derives metadata for every entry.
/// An omitted field takes the derived value. An empty written entry or a
/// matching written field is `W-REDUNDANT`, and a conflicting field is
/// `E-DERIVED`. `objects` are the feature's object names.
pub fn params(
    id: &str,
    manifest: &mut Manifest,
    objects: &[String],
    declared: &[ParamDeclaration],
    text: Option<&str>,
    out: &mut Derivation,
) {
    for (file, _, declaration) in declared {
        manifest
            .params
            .entry(declaration.name.clone())
            .and_modify(|entry| {
                if let Some((first_file, first_line)) = &mut entry.get_mut().implicit
                    && first_file == file
                {
                    *first_line = (*first_line).min(declaration.line);
                }
            })
            .or_insert_with(|| {
                Spanned::new(
                    0..0,
                    Param {
                        implicit: Some((file.clone(), declaration.line)),
                        ..Default::default()
                    },
                )
            });
    }
    for (name, entry) in manifest.params.iter_mut() {
        let line = |key: &str| text.and_then(|t| key_line(t, &["params", name.as_str(), key]));
        let param = entry.get_mut();
        let ours: Vec<&ParamDeclaration> = declared
            .iter()
            .filter(|(_, _, decl)| &decl.name == name && decl.prefix.is_none())
            .collect();
        let entry_key = format!("params.{name}");
        if let Some((file, line)) = &param.implicit {
            out.fields.push(field(
                &entry_key,
                "source declaration",
                Origin::Derived,
                None,
                Source::file(format!("{id}/{file}"), Some(*line)),
                MANIFEST_FILE,
            ));
        } else if *param == Param::default()
            && declared.iter().any(|(_, _, decl)| &decl.name == name)
            && let Some(line) = text.and_then(|text| {
                locate(text, &["params", name], |span, value| {
                    value
                        .as_table()?
                        .is_empty()
                        .then(|| line_of(text, span.start))
                })
            })
        {
            out.problems.push(
                Problem::new(
                    codes::W_REDUNDANT,
                    Some(id),
                    format!("{id}/{MANIFEST_FILE}"),
                    format!("leave the empty `{entry_key}` entry out because the sources already declare it"),
                )
                .at_line(Some(line)),
            );
        }
        // object: the one object whose sources declare it, else the only object.
        let owners: Vec<&str> = {
            let mut owners: Vec<&str> = ours.iter().filter_map(|(_, o, _)| o.as_deref()).collect();
            owners.sort_unstable();
            owners.dedup();
            owners
        };
        let (derived_object, object_from) = match (owners.as_slice(), objects) {
            ([owner], _) => {
                let file = ours
                    .iter()
                    .find(|(_, o, _)| o.as_deref() == Some(*owner))
                    .expect("owner");
                (
                    Some((*owner).to_string()),
                    Source::file(format!("{id}/{}", file.0), Some(file.2.line)),
                )
            }
            ([], [only]) => (
                Some(only.clone()),
                Source::rule("only object of build.toml"),
            ),
            _ => (None, Source::rule("sources")),
        };
        let key = |k: &str| format!("{entry_key}.{k}");
        let prefixed: Vec<_> = declared
            .iter()
            .filter(|(_, _, decl)| &decl.name == name && decl.prefix.is_some())
            .collect();
        let (derived_object, object_from) = match (&derived_object, prefixed.as_slice()) {
            (None, [(file, Some(owner), decl)]) => (
                Some(owner.clone()),
                Source::file(format!("{id}/{file}"), Some(decl.line)),
            ),
            _ => (derived_object, object_from),
        };
        resolve(
            id,
            MANIFEST_FILE,
            &key("object"),
            &mut param.object,
            derived_object,
            &object_from,
            line("object"),
            out,
            |a, b| a == b,
            |v| v.clone(),
        );
        let mut builtin_names = prefixed
            .into_iter()
            .filter(|(_, owner, _)| {
                owner.is_none() || param.object.is_none() || owner == &param.object
            })
            .filter_map(|(_, _, decl)| decl.builtin_name());
        param.builtin_name = builtin_names
            .next()
            .filter(|first| builtin_names.all(|name| name == *first));
        // The declarations in the parameter's object (and in files no object compiles).
        let mine: Vec<&ParamDeclaration> = ours
            .iter()
            .copied()
            .filter(|(_, o, _)| o.is_none() || param.object.is_none() || o == &param.object)
            .collect();
        let first = mine
            .first()
            .map(|(file, _, d)| Source::file(format!("{id}/{file}"), Some(d.line)));
        let from = first.unwrap_or_else(|| Source::rule("sources"));
        let derived_kind = param_kind(&mine);
        // An enum is a string or number parameter with listed values.
        let fits = |written: &ParamType, derived: &ParamType| {
            written == derived || (*written == ParamType::Enum && *derived != ParamType::Bool)
        };
        resolve(
            id,
            MANIFEST_FILE,
            &key("type"),
            &mut param.kind,
            derived_kind,
            &from,
            line("type"),
            out,
            |w, d| fits(w, d),
            |v| v.as_str().to_string(),
        );
        let derived_perm = param_perm(&mine);
        resolve(
            id,
            MANIFEST_FILE,
            &key("perm"),
            &mut param.perm,
            derived_perm,
            &from,
            line("perm"),
            out,
            |a, b| a == b,
            |v| format!("0o{v:o}"),
        );
        let derived_default = if param.required || param.array {
            None
        } else {
            let mut defaults = mine.iter().map(|(_, _, decl)| decl.default.as_ref());
            defaults
                .next()
                .flatten()
                .filter(|first| defaults.all(|default| default == Some(*first)))
                .map(|value| match (param.kind, value) {
                    (Some(ParamType::Enum), Value::Integer(number)) => {
                        Value::String(number.to_string())
                    }
                    _ => value.clone(),
                })
        };
        if matches!(derived_default, Some(Value::Boolean(_)))
            && let Some(Value::Integer(value @ (0 | 1))) = param.default
        {
            param.default = Some(Value::Boolean(value == 1));
        }
        resolve(
            id,
            MANIFEST_FILE,
            &key("default"),
            &mut param.default,
            derived_default,
            &Source::rule("source initializer"),
            line("default"),
            out,
            |_, _| false,
            Value::to_string,
        );
        let mut descriptions = declared
            .iter()
            .filter(|(_, owner, decl)| {
                &decl.name == name
                    && (owner.is_none() || param.object.is_none() || owner == &param.object)
            })
            .flat_map(|(_, _, decl)| &decl.descriptions);
        let derived_description = descriptions
            .next()
            .filter(|first| descriptions.all(|description| description == *first))
            .cloned();
        let description_from = Source::rule("source parameter description");
        if let (Some(written), Some(derived)) = (&param.description, &derived_description)
            && written != derived
        {
            out.conflict(
                id,
                MANIFEST_FILE,
                line("description"),
                &key("description"),
                &format!("{written:?}"),
                &format!("{derived:?}"),
                &description_from,
            );
        } else {
            resolve(
                id,
                MANIFEST_FILE,
                &key("description"),
                &mut param.description,
                derived_description,
                &description_from,
                line("description"),
                out,
                |_, _| false,
                String::clone,
            );
        }
    }
}

/// The type `declarations` (of one parameter, in its object) give alike,
/// if they all give one: `None` without a declaration, with a callback
/// parameter, or with two types.
pub fn param_kind(declarations: &[&ParamDeclaration]) -> Option<ParamType> {
    let mut kinds = declarations.iter().map(|(_, _, d)| d.kind.map(|(k, _)| k));
    let first = kinds.next()??;
    kinds.all(|k| k == Some(first)).then_some(first)
}

/// The permission `declarations` give alike, if they all give one literal.
pub fn param_perm(declarations: &[&ParamDeclaration]) -> Option<i64> {
    let mut perms = declarations.iter().map(|(_, _, d)| d.perm);
    let first = perms.next()??;
    perms.all(|p| p == Some(first)).then_some(first)
}

/// Fills `slot` with `derived` when nothing is written, and compares a
/// written value with it: `same` (enum against its base type counts as an
/// override that is not redundant) is `W-REDUNDANT` when equal, otherwise
/// `E-DERIVED`.
#[expect(
    clippy::too_many_arguments,
    reason = "the key, its slot, the derived value with its origin and line, and how to compare and show the values"
)]
fn resolve<T: PartialEq + Clone>(
    id: &str,
    file: &'static str,
    key: &str,
    slot: &mut Option<T>,
    derived: Option<T>,
    from: &Source,
    line: Option<usize>,
    out: &mut Derivation,
    fits: impl Fn(&T, &T) -> bool,
    show: impl Fn(&T) -> String,
) {
    match (slot.as_ref(), derived) {
        (None, Some(derived)) => {
            out.fields.push(field(
                key,
                &show(&derived),
                Origin::Derived,
                None,
                from.clone(),
                file,
            ));
            *slot = Some(derived);
        }
        (Some(written), Some(derived)) if *written == derived => {
            out.redundant(id, file, line, key, from);
            out.fields.push(field(
                key,
                &show(written),
                Origin::Derived,
                None,
                from.clone(),
                file,
            ));
        }
        (Some(written), Some(derived)) if fits(written, &derived) => out.fields.push(field(
            key,
            &show(written),
            Origin::Override,
            Some(show(&derived)),
            from.clone(),
            file,
        )),
        (Some(written), Some(derived)) => {
            out.conflict(id, file, line, key, &show(written), &show(&derived), from);
        }
        (Some(_), None) | (None, None) => {}
    }
}

/// A module (object) of a feature as `explain` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Module {
    /// The object (`.ko`) name.
    pub name: String,
    /// The module directory, relative to the feature; empty for an object
    /// whose root source is at the feature root.
    pub dir: String,
    /// The root source, relative to the feature.
    pub entry: String,
    /// The symbols of the export golden that the module exports.
    pub exports: Vec<Export>,
    /// The `[params]` entries the module declares.
    pub params: Vec<String>,
    /// The generated glue of the module: the number of entries of each
    /// kind.
    pub glue: std::collections::BTreeMap<String, usize>,
}

/// An exported symbol as the export golden lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Export {
    pub name: String,
    /// `EXPORT_SYMBOL_GPL`.
    pub gpl: bool,
}

/// The export golden that `explain` reads, relative to the feature.
pub const EXPORT_GOLDEN: &str = "abi/expected-exports.symvers";

/// The exports a golden lists (`crc<TAB>name<TAB>module<TAB>kind`), in its
/// order.
pub fn golden_exports(text: &str) -> Vec<Export> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut columns = line.split('\t');
            let name = columns.nth(1)?;
            let kind = columns.nth(1).unwrap_or_default();
            Some(Export {
                name: name.to_string(),
                gpl: kind.ends_with("_GPL"),
            })
        })
        .collect()
}

/// The glue entries of `object` by kind (its `LUNAR_RUST_HELPER` functions
/// as `helper`), and the names its glue exports.
fn object_glue(object: &Object) -> (std::collections::BTreeMap<String, usize>, Vec<String>) {
    let mut kinds = std::collections::BTreeMap::new();
    let mut exports = Vec::new();
    let Some(glue) = &object.derived_glue else {
        return (kinds, exports);
    };
    for entry in glue.glue_entries() {
        let kind = match entry {
            GlueEntry::Export { prototype, .. } => {
                exports.extend(prototype_name(prototype).map(str::to_string));
                "export"
            }
            GlueEntry::Hook { .. } => "hook",
            GlueEntry::Callback { .. } => "callback",
            GlueEntry::Native { .. } => "native",
            GlueEntry::Trace { .. } => "trace",
            GlueEntry::Indirect { .. } => "indirect",
            GlueEntry::Declared { data, export } => {
                if export.is_some() {
                    exports.push(data.name.clone());
                }
                "data"
            }
            GlueEntry::Srcu { .. } => "srcu",
            GlueEntry::AtomicNotifierHead { .. } => "atomic_notifier_head",
            GlueEntry::PercpuSpinlock { .. } => "percpu_spinlock",
            GlueEntry::PercpuRwlock { .. } => "percpu_rwlock",
        };
        *kinds.entry(kind.to_string()).or_insert(0) += 1;
    }
    if !glue.helpers.is_empty() {
        kinds.insert("helper".to_string(), glue.helpers.len());
    }
    (kinds, exports)
}

/// The root source of `object` as `explain` shows it: the Rust leaf of an
/// object with glue (its only Rust source), else a `main.rs` among its
/// sources and parts, otherwise its first source.
fn entry(object: &Object) -> String {
    let rust_root = object
        .glue
        .then(|| object.rust_leaf())
        .flatten()
        .or_else(|| {
            object
                .all_sources()
                .map(String::as_str)
                .find(|source| source.rsplit('/').next() == Some(RUST_ROOT))
        });
    rust_root
        .or(object.sources.first().map(String::as_str))
        .unwrap_or_default()
        .to_string()
}

/// The modules of a feature with the files `paths`, its objects (derived or
/// written) in `build`, its `[params]` in `manifest` and the exports of its
/// golden `golden`. `source_exports` gives the names a source file
/// (relative to the feature) exports. With one object every export of the
/// golden is the module's; with several, a module exports what its glue,
/// the files of its directory and the sources of the object and its parts
/// export. The entry is the declared Rust root, otherwise the first source,
/// and the directory is that of the entry.
pub fn modules(
    paths: &[String],
    build: &BuildSpec,
    manifest: Option<&Manifest>,
    golden: &[Export],
    source_exports: impl Fn(&str) -> Vec<String>,
) -> Vec<Module> {
    let objects: Vec<&Object> = build.object.iter().map(Spanned::get_ref).collect();
    let single = objects.len() == 1;
    objects
        .iter()
        .map(|object| {
            let entry = entry(object);
            let dir = match entry.split_once('/') {
                Some((dir, _)) => dir.to_string(),
                None => String::new(),
            };
            let (glue, glue_exports) = object_glue(object);
            let exports = if single {
                golden.to_vec()
            } else {
                // Every source the object and its parts list, wherever it
                // is, and the files of the module directory that no other
                // object lists.
                let mut scope: Vec<&String> = object.all_sources().collect();
                if !dir.is_empty() {
                    let prefix = format!("{dir}/");
                    let listed_elsewhere = |path: &String| {
                        objects.iter().any(|other| {
                            !std::ptr::eq(*other, *object) && other.all_sources().any(|s| s == path)
                        })
                    };
                    scope.extend(
                        paths
                            .iter()
                            .filter(|p| p.starts_with(&prefix) && !listed_elsewhere(p)),
                    );
                }
                scope.sort();
                scope.dedup();
                let mut names = glue_exports;
                for path in scope {
                    names.extend(source_exports(path));
                }
                golden
                    .iter()
                    .filter(|e| names.contains(&e.name))
                    .cloned()
                    .collect()
            };
            let params = manifest
                .map(|m| {
                    m.params
                        .iter()
                        .filter(|(_, p)| {
                            p.get_ref().object.as_deref() == Some(object.name.as_str())
                        })
                        .map(|(name, _)| name.clone())
                        .collect()
                })
                .unwrap_or_default();
            Module {
                name: object.name.clone(),
                dir,
                entry,
                exports,
                params,
                glue,
            }
        })
        .collect()
}

/// Reads what the sources of each object of `build` state of its module
/// (license, authors, description; [`modinfo::scan_object`], the Rust
/// module macros as the facts `modules` give them) into the object, and
/// derives the feature's SPDX expression from its sources' headers when
/// `manifest.toml` leaves `[license]` out. What the sources
/// state wins: a value `manifest.toml` also writes must agree with it.
///
/// - `[license]` left out: a feature with objects takes the one expression
///   its sources' headers give; headers that differ, or none, are `E-LIC`,
///   and so is a feature without objects (nothing states its license).
///   Written without `files` and equal to the headers' expression, it is
///   `W-REDUNDANT`. Written, each module license a source states must be
///   one the expression of that source allows
///   ([`modinfo::module_licenses`]), else `E-LIC`.
/// - `authors` written: a module whose sources state other authors is
///   `E-DERIVED`; when every module that states authors states these and
///   no C object needs them for its generated lines, `W-REDUNDANT`.
///
/// `text` is `manifest.toml`, for the lines of its keys.
#[expect(
    clippy::too_many_arguments,
    reason = "the derivation needs the feature, its files, both descriptions, the module facts and a reader of the C sources"
)]
pub fn modinfo(
    id: &str,
    paths: &[String],
    manifest: &mut Manifest,
    build: &mut BuildSpec,
    text: Option<&str>,
    modules: &RustModules,
    mut read: impl FnMut(&str) -> Option<String>,
    out: &mut Derivation,
) {
    let mut unclear = Vec::new();
    for object in &mut build.object {
        let object = object.get_mut();
        let (stated, found) = modinfo::scan_object(object, modules, &mut read);
        object.stated = stated;
        unclear.extend(found);
    }
    let objects: Vec<&Object> = build.object.iter().map(Spanned::get_ref).collect();
    // A C file that no object compiles (a header, an included .inc or .c)
    // states module information for the sources that include it, where
    // lunar does not see it.
    if objects.iter().any(|object| object.appends_modinfo()) {
        let compiled: std::collections::BTreeSet<&String> = objects
            .iter()
            .flat_map(|object| object.all_sources())
            .chain(
                build
                    .contribute
                    .iter()
                    .flat_map(|c| c.get_ref().sources.iter()),
            )
            .collect();
        for path in paths
            .iter()
            .filter(|p| modinfo::may_be_included(p) && !compiled.contains(p))
        {
            if let Some(text) = read(path) {
                unclear.extend(modinfo::scan_c_header(path, &text));
            }
        }
    }
    for found in unclear {
        out.problems.push(
            Problem::new(
                codes::E_MODINFO,
                Some(id),
                format!("{id}/{}", found.file),
                found.message,
            )
            .at_line(Some(found.line)),
        );
    }
    let license_line = text.and_then(|text| key_line(text, &["license"]));
    let headers = modinfo::source_spdx(paths, &mut read);
    let lic = |message: String, file: String, line: Option<usize>| {
        Problem::new(codes::E_LIC, Some(id), format!("{id}/{file}"), message).at_line(line)
    };
    match &manifest.license {
        None if objects.is_empty() => out.problems.push(lic(
            format!("the feature builds no object, so no source states its license; write [license] spdx in {MANIFEST_FILE}"),
            MANIFEST_FILE.to_string(),
            None,
        )),
        None => match headers.iter().collect::<Vec<_>>().as_slice() {
            [] => out.problems.push(lic(
                format!("no source has an SPDX-License-Identifier header to take the feature's license from; write [license] spdx in {MANIFEST_FILE}"),
                MANIFEST_FILE.to_string(),
                None,
            )),
            [(spdx, (file, line))] => {
                manifest.derived_spdx = Some((*spdx).clone());
                out.fields.push(field(
                    "license.spdx",
                    spdx,
                    Origin::Derived,
                    None,
                    Source::file(file.clone(), Some(*line)),
                    MANIFEST_FILE,
                ));
            }
            several => {
                let list: Vec<String> = several
                    .iter()
                    .map(|(spdx, (file, line))| format!("{spdx} ({file}:{line})"))
                    .collect();
                out.problems.push(lic(
                    format!("the SPDX headers of the sources differ ({}); write [license] in {MANIFEST_FILE} with spdx and files", list.join(", ")),
                    MANIFEST_FILE.to_string(),
                    None,
                ));
            }
        },
        Some(license) => {
            let written = super::manifest::normalize_spdx(&license.spdx);
            if let [(spdx, (file, line))] = headers.iter().collect::<Vec<_>>().as_slice()
                && license.files.is_empty()
                && !objects.is_empty()
                && **spdx == written
            {
                let from = Source::rule(format!("the SPDX headers of the sources ({file}:{line})"));
                out.redundant(id, MANIFEST_FILE, license_line, "license", &from);
                out.fields.push(field(
                    "license.spdx",
                    spdx,
                    Origin::Derived,
                    None,
                    Source::file(file.clone(), Some(*line)),
                    MANIFEST_FILE,
                ));
            }
            for object in &objects {
                let Some(stated) = &object.stated.license else {
                    continue;
                };
                let (Some(value), Some(spdx)) = (&stated.value, manifest.spdx_of(&stated.file)) else {
                    continue;
                };
                let allowed = modinfo::module_licenses(&spdx);
                let wrong = if allowed.is_empty() {
                    // Only a proprietary expression is compared then: a
                    // GPL-compatible module license contradicts it.
                    modinfo::is_proprietary(&spdx) && modinfo::GPL_COMPATIBLE.contains(&value.as_str())
                } else {
                    !allowed.contains(&value.as_str())
                };
                if wrong {
                    let allows = if allowed.is_empty() {
                        "no GPL-compatible module license".to_string()
                    } else {
                        allowed.iter().map(|l| format!("{l:?}")).collect::<Vec<_>>().join(", ")
                    };
                    out.problems.push(lic(
                        format!(
                            "module {} states the license {value:?}, but {} is under {spdx} in {MANIFEST_FILE}, which allows {allows}; change one of them",
                            object.name,
                            stated.file,
                        ),
                        stated.file.clone(),
                        Some(stated.line),
                    ));
                }
            }
        }
    }

    // The objects whose sources state readable authors, with where.
    type Authors<'a> = (
        &'a Object,
        &'a modinfo::Stated<Vec<String>>,
        &'a Vec<String>,
    );
    let stating: Vec<Authors<'_>> = objects
        .iter()
        .filter_map(|object| {
            let stated = object.stated.authors.as_ref()?;
            Some((*object, stated, stated.value.as_ref()?))
        })
        .collect();
    for (object, stated, authors) in &stating {
        out.fields.push(field(
            &format!("modules.{}.authors", object.name),
            &authors.join(", "),
            Origin::Derived,
            None,
            Source::file(stated.file.clone(), Some(stated.line)),
            MANIFEST_FILE,
        ));
    }
    for object in &objects {
        for (key, stated) in [
            ("license", &object.stated.license),
            ("description", &object.stated.description),
        ] {
            if let Some(modinfo::Stated {
                value: Some(value),
                file,
                line,
            }) = stated
            {
                out.fields.push(field(
                    &format!("modules.{}.{key}", object.name),
                    value,
                    Origin::Derived,
                    None,
                    Source::file(file.clone(), Some(*line)),
                    MANIFEST_FILE,
                ));
            }
        }
    }
    if let Some(written) = &manifest.authors {
        let line = text.and_then(|text| key_line(text, &["authors"]));
        let quoted = |list: &[String]| {
            format!(
                "[{}]",
                list.iter()
                    .map(|a| format!("{a:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut agree = true;
        for (_, stated, authors) in &stating {
            if *authors != written {
                agree = false;
                out.conflict(
                    id,
                    MANIFEST_FILE,
                    line,
                    "authors",
                    &quoted(written),
                    &quoted(authors),
                    &Source::file(stated.file.clone(), Some(stated.line)),
                );
            }
        }
        // A C object that states no authors gets generated MODULE_AUTHOR
        // lines from `authors`.
        let needed = objects
            .iter()
            .any(|object| object.appends_modinfo() && object.stated.authors.is_none());
        if let Some((_, stated, _)) = stating.first()
            && agree
            && !needed
        {
            out.redundant(
                id,
                MANIFEST_FILE,
                line,
                "authors",
                &Source::file(stated.file.clone(), Some(stated.line)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::rust_runtime::lunar;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn one_object_is_derived_from_the_root() {
        let derived = objects(
            "mm/x",
            &paths(&["main.rs", "ffi/mod.rs"]),
            &[],
            &SourceFacts::default(),
            &[],
        )
        .unwrap();
        assert_eq!(derived, [plain_object("x", vec!["main.rs".into()])]);
        let derived = objects(
            "mm/x",
            &paths(&["x.c", "x.h"]),
            &[],
            &SourceFacts::default(),
            &[],
        )
        .unwrap();
        assert_eq!(derived, [plain_object("x", vec!["x.c".into()])]);
        assert!(
            objects(
                "mm/x",
                &paths(&["patches/a.patch", "y.c"]),
                &[],
                &SourceFacts::default(),
                &[]
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            objects(
                "mm/x",
                &paths(&["main.rs", "x.c"]),
                &[],
                &SourceFacts::default(),
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn an_object_takes_the_other_c_and_assembly_files_of_its_directory() {
        let none = SourceFacts::default();
        let files = paths(&[
            "contrib/host/c.c",
            "ffi/b.c",
            "ffi/mod.rs",
            "inc.c",
            "main.rs",
            "patches/a.c",
            "sub/s.c",
            "z.S",
        ]);
        let excluded = ["inc.c".to_string(), "sub".to_string()];
        let derived = objects("mm/x", &files, &[], &none, &excluded).unwrap();
        assert_eq!(derived[0].sources, ["main.rs", "ffi/b.c", "z.S"]);
        // A left-out directory is no module directory beside the root, and a
        // left-out file no root.
        let files = paths(&["main.rs", "helper/helper.c", "helper/x.c"]);
        let derived = objects("mm/x", &files, &[], &none, &["helper".to_string()]).unwrap();
        assert_eq!(derived.len(), 1);
        assert_eq!(derived[0].sources, ["main.rs"]);
        let files = paths(&["main.rs", "a/a.c"]);
        let derived = objects("mm/x", &files, &[], &none, &["main.rs".to_string()]).unwrap();
        assert_eq!(derived[0].sources, ["a/a.c"]);
        // A module directory's own files, its FFI boundary included; not common/.
        // A C root stays alone.
        let files = paths(&["a/a.c", "a/y.c", "b/ffi/x.c", "b/main.rs", "common/c.c"]);
        let derived = objects("mm/x", &files, &[], &none, &[]).unwrap();
        assert_eq!(derived[0].sources, ["a/a.c"]);
        assert_eq!(derived[1].sources, ["b/main.rs", "b/ffi/x.c"]);
        let derived = objects("mm/x", &paths(&["x.c", "y.c"]), &[], &none, &[]).unwrap();
        assert_eq!(derived[0].sources, ["x.c"]);
        // Written with the same sources in that order: W-REDUNDANT; another order or
        // set is the link order a person chose.
        let files = ["main.rs", "ffi/mod.rs", "ffi/b.c", "z.S"];
        let written = "object = [{ name = \"demo\", sources = [\"main.rs\", \"ffi/b.c\", \"z.S\"], when = \"enable\" }]\n";
        let (_, d) = build_of(&files, written);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        let (_, d) = build_of(
            &files,
            &written.replace("\"ffi/b.c\", \"z.S\"", "\"z.S\", \"ffi/b.c\""),
        );
        assert!(
            codes(&d).is_empty() && d.fields.is_empty(),
            "{:?}",
            d.problems
        );
        // flags.not_built leaves a file out of the derived sources.
        let (spec, d) = build_of(&files, "[flags]\nnot_built = [\"z.S\"]\n");
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(spec.object[0].get_ref().sources, ["main.rs", "ffi/b.c"]);
    }

    #[test]
    fn module_directories_are_derived_in_name_or_modules_order() {
        let files = paths(&[
            "b/main.rs",
            "a/main.rs",
            "c/c.c",
            "ffi/mod.rs",
            "common/mod.rs",
            "d/other.c",
        ]);
        let names = |objects: Vec<Object>| objects.into_iter().map(|o| o.name).collect::<Vec<_>>();
        assert_eq!(
            names(objects("mm/x", &files, &[], &SourceFacts::default(), &[]).unwrap()),
            ["a", "b", "c"]
        );
        let order = paths(&["c", "a", "b"]);
        assert_eq!(
            names(objects("mm/x", &files, &order, &SourceFacts::default(), &[]).unwrap()),
            ["c", "a", "b"]
        );
        assert!(
            objects(
                "mm/x",
                &files,
                &paths(&["a", "b"]),
                &SourceFacts::default(),
                &[]
            )
            .is_err()
        );
        assert!(
            objects(
                "mm/x",
                &paths(&["main.rs", "a/main.rs"]),
                &[],
                &SourceFacts::default(),
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn a_module_directory_with_two_entry_candidates_is_reported() {
        let files = ["a/main.rs", "a/a.c", "b/b.c"];
        let why = objects("mm/x", &paths(&files), &[], &SourceFacts::default(), &[]).unwrap_err();
        assert!(why.contains("a/a.c") && why.contains("a/main.rs"), "{why}");
        let (spec, d) = build_of(&files, "");
        assert_eq!(codes(&d), [codes::E_LAYOUT]);
        assert!(spec.object.is_empty());
        assert!(
            d.problems[0].message.contains("a/a.c and a/main.rs"),
            "{}",
            d.problems[0].message
        );
    }

    use crate::build::manifest::options::{EnableDefaults, vendor_symbol_prefix};
    use crate::build::problem::Level;
    use lunar_plugin_api::facts::{ModuleFile, ModuleName, StatedModinfo};

    const MANIFEST: &str = "name = \"Demo\"\nlicense = { spdx = \"GPL-2.0\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n";
    const ID: &str = "tests/demo";

    fn manifest(extra: &str) -> (Manifest, String) {
        let text = format!("{MANIFEST}{extra}");
        (Manifest::parse(&text).unwrap(), text)
    }

    fn codes(d: &Derivation) -> Vec<&'static str> {
        d.problems.iter().map(|p| p.code).collect()
    }

    fn origin(d: &Derivation, key: &str) -> Option<Origin> {
        d.fields.iter().find(|f| f.key == key).map(|f| f.origin)
    }

    /// The enable derivation of `config` for the demo manifest.
    fn enable_of(config: &str) -> Derivation {
        let (m, _) = manifest("");
        let prefix = vendor_symbol_prefix("lunar");
        let defaults = EnableDefaults::new(ID, &prefix, "", &m.support.modes, &m.name);
        let options = Options::parse_with(config, &defaults).unwrap();
        let mut out = Derivation::default();
        enable(ID, &options, &m, config, &mut out);
        out
    }

    /// The module information derived for `manifest` (TOML) with the
    /// objects `build` (TOML) and the files `files` (path and text).
    fn modinfo_of(manifest: &str, build: &str, files: &[(&str, &str)]) -> (Manifest, Derivation) {
        let mut m = Manifest::parse(manifest).unwrap();
        let mut b = BuildSpec::parse(build).unwrap();
        let paths: Vec<String> = files.iter().map(|(p, _)| p.to_string()).collect();
        let modules = crate::build::facts::recorded::facts(files, Some(&b))
            .modules
            .unwrap();
        let mut out = Derivation::default();
        let read = |path: &str| {
            files
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, t)| t.to_string())
        };
        modinfo(
            ID,
            &paths,
            &mut m,
            &mut b,
            Some(manifest),
            &modules,
            read,
            &mut out,
        );
        (m, out)
    }

    const BARE: &str = "name = \"Demo\"\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";
    const ONE_C: &str = "[[object]]\nname = \"demo\"\nsources = [\"demo.c\"]\nwhen = \"enable\"\n";
    const ONE_RS: &str =
        "[[object]]\nname = \"demo\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n";
    const GPL_C: &str = "// SPDX-License-Identifier: GPL-2.0\nint x;\n";
    const MAIN_RS: &str = "// SPDX-License-Identifier: GPL-2.0-only\nlunar::module! {\n    type: D,\n    name: \"demo\",\n    authors: [\"A\"],\n    description: \"Demo module\",\n    license: \"GPL v2\",\n}\n";

    #[test]
    fn license_comes_from_the_headers_when_left_out() {
        let (m, d) = modinfo_of(
            BARE,
            ONE_C,
            &[
                ("demo.c", GPL_C),
                ("demo.h", "/* SPDX-License-Identifier: GPL-2.0-only */\n"),
            ],
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(m.spdx(), Some("GPL-2.0-only"));
        assert_eq!(origin(&d, "license.spdx"), Some(Origin::Derived));

        let (m, d) = modinfo_of(
            BARE,
            ONE_C,
            &[
                ("demo.c", GPL_C),
                ("x.h", "// SPDX-License-Identifier: MIT\n"),
            ],
        );
        assert_eq!(codes(&d), [codes::E_LIC]);
        assert!(
            d.problems[0].message.contains("differ"),
            "{}",
            d.problems[0].message
        );
        assert_eq!(m.spdx(), None);

        let (_, d) = modinfo_of(BARE, ONE_C, &[("demo.c", "int x;\n")]);
        assert_eq!(codes(&d), [codes::E_LIC]);
        // A feature without objects states its license in the manifest.
        let (_, d) = modinfo_of(BARE, "", &[("patches/a.patch", "")]);
        assert_eq!(codes(&d), [codes::E_LIC]);
        assert!(
            d.problems[0].message.contains("no object"),
            "{}",
            d.problems[0].message
        );
        let (_, d) = modinfo_of(&format!("{BARE}[license]\nspdx = \"GPL-2.0\"\n"), "", &[]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
    }

    #[test]
    fn a_written_license_equal_to_the_headers_is_redundant() {
        let written = format!("{BARE}[license]\nspdx = \"GPL-2.0-only\"\n");
        let (m, d) = modinfo_of(&written, ONE_C, &[("demo.c", GPL_C)]);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(7));
        assert_eq!(m.spdx(), Some("GPL-2.0-only"));
        // With files, or another expression, it is not.
        let files =
            format!("{BARE}[license]\nspdx = \"GPL-2.0-only\"\nfiles = {{ \"x.c\" = \"MIT\" }}\n");
        let (_, d) = modinfo_of(&files, ONE_C, &[("demo.c", GPL_C)]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
    }

    #[test]
    fn a_stated_module_license_must_fit_a_written_license() {
        let written = |spdx: &str| format!("{BARE}[license]\nspdx = \"{spdx}\"\n");
        let src = "// SPDX-License-Identifier: GPL-2.0\nMODULE_LICENSE(\"Dual BSD/GPL\");\n";
        let (_, d) = modinfo_of(&written("GPL-2.0"), ONE_C, &[("demo.c", src)]);
        assert_eq!(
            codes(&d),
            [codes::W_REDUNDANT, codes::E_LIC],
            "{:?}",
            d.problems
        );
        let lic = &d.problems[1];
        assert_eq!(
            (lic.file.as_str(), lic.line),
            ("tests/demo/demo.c", Some(2))
        );
        let (_, d) = modinfo_of(
            &written("BSD-3-Clause OR GPL-2.0-only"),
            ONE_C,
            &[("demo.c", src)],
        );
        assert!(!codes(&d).contains(&codes::E_LIC), "{:?}", d.problems);
        // `files` decides the expression of the stated source.
        let files = format!(
            "{BARE}[license]\nspdx = \"GPL-2.0\"\nfiles = {{ \"demo.c\" = \"GPL-2.0 OR BSD-2-Clause\" }}\n"
        );
        let (_, d) = modinfo_of(&files, ONE_C, &[("demo.c", src)]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        // Left out, nothing is compared: the sources are the only word.
        let (_, d) = modinfo_of(
            BARE,
            ONE_C,
            &[(
                "demo.c",
                "// SPDX-License-Identifier: GPL-2.0\nMODULE_LICENSE(\"Proprietary\");\n",
            )],
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        // A proprietary expression allows no GPL-compatible module license.
        let proprietary =
            "// SPDX-License-Identifier: LicenseRef-Proprietary\nMODULE_LICENSE(\"GPL\");\n";
        let (_, d) = modinfo_of(
            &written("LicenseRef-Proprietary"),
            ONE_C,
            &[("demo.c", proprietary)],
        );
        assert!(codes(&d).contains(&codes::E_LIC), "{:?}", d.problems);
        let (_, d) = modinfo_of(
            &written("LicenseRef-Proprietary"),
            ONE_C,
            &[("demo.c", &proprietary.replace("\"GPL\"", "\"Proprietary\""))],
        );
        assert!(!codes(&d).contains(&codes::E_LIC), "{:?}", d.problems);
    }

    #[test]
    fn module_information_lunar_cannot_follow_is_e_modinfo() {
        let conditional = "// SPDX-License-Identifier: GPL-2.0\n#ifdef CONFIG_X\nMODULE_LICENSE(\"GPL\");\n#endif\n";
        let (_, d) = modinfo_of(BARE, ONE_C, &[("demo.c", conditional)]);
        assert_eq!(codes(&d), [codes::E_MODINFO], "{:?}", d.problems);
        assert_eq!(
            (d.problems[0].file.as_str(), d.problems[0].line),
            ("tests/demo/demo.c", Some(3))
        );
        // A header that states module information, for a C object that
        // gets the generated block.
        let header = (
            "demo.h",
            "/* SPDX-License-Identifier: GPL-2.0 */\nMODULE_AUTHOR(\"A\");\n",
        );
        let (_, d) = modinfo_of(BARE, ONE_C, &[("demo.c", GPL_C), header]);
        assert_eq!(codes(&d), [codes::E_MODINFO], "{:?}", d.problems);
        let none = format!("{ONE_C}modinfo = \"none\"\n");
        let (_, d) = modinfo_of(BARE, &none, &[("demo.c", GPL_C), header]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        // So does an included file that no object compiles; a source of
        // the object is read as one.
        let inc = ("demo.inc", "MODULE_LICENSE(\"GPL\");\n");
        let (_, d) = modinfo_of(BARE, ONE_C, &[("demo.c", GPL_C), inc]);
        assert_eq!(codes(&d), [codes::E_MODINFO], "{:?}", d.problems);
        let stated = (
            "demo.c",
            "// SPDX-License-Identifier: GPL-2.0\nMODULE_LICENSE(\"GPL\");\n",
        );
        let (_, d) = modinfo_of(BARE, ONE_C, &[stated]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
    }

    #[test]
    fn written_authors_agree_with_the_sources() {
        let authors = |list: &str| format!("authors = [{list}]\n{BARE}");
        let (_, d) = modinfo_of(&authors("\"A\""), ONE_RS, &[("main.rs", MAIN_RS)]);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(1));
        assert_eq!(origin(&d, "modules.demo.authors"), Some(Origin::Derived));
        assert_eq!(
            origin(&d, "modules.demo.description"),
            Some(Origin::Derived)
        );
        let (_, d) = modinfo_of(&authors("\"B\""), ONE_RS, &[("main.rs", MAIN_RS)]);
        assert_eq!(codes(&d), [codes::E_DERIVED]);
        assert!(
            d.problems[0].message.contains("main.rs:5"),
            "{}",
            d.problems[0].message
        );
        // A C object without MODULE_AUTHOR takes them for its generated
        // lines, so they are needed.
        let two =
            format!("{ONE_RS}[[object]]\nname = \"c\"\nsources = [\"c.c\"]\nwhen = \"enable\"\n");
        let (_, d) = modinfo_of(
            &authors("\"A\""),
            &two,
            &[("main.rs", MAIN_RS), ("c.c", GPL_C)],
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        let module = "// SPDX-License-Identifier: GPL-2.0\nlunar::module! { type: D, name: \"d\", description: \"x\" }\n";
        let (_, d) = modinfo_of(
            &authors("\"LunarKernel Developers\""),
            ONE_RS,
            &[("main.rs", module)],
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        let (_, d) = modinfo_of(&authors("\"B\""), ONE_RS, &[("main.rs", module)]);
        assert_eq!(codes(&d), [codes::E_DERIVED]);
    }

    #[test]
    fn enable_type_left_out_written_alike_or_otherwise() {
        let d = enable_of("[enable]\n");
        assert_eq!(origin(&d, "enable.type"), Some(Origin::Derived));
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        let d = enable_of("[enable]\ntype = \"tristate\"\n");
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(2));
        // W-REDUNDANT is a lint: an error until it is lowered.
        assert_eq!(d.problems[0].level, Level::Error);
        let d = enable_of("[enable]\ntype = \"bool\"\n");
        assert_eq!(codes(&d), [codes::E_DERIVED]);
        assert_eq!(d.problems[0].level, Level::Error);
        assert!(
            d.problems[0].message.contains("tristate"),
            "{}",
            d.problems[0].message
        );
        assert_eq!(origin(&d, "enable.type"), None);
    }

    #[test]
    fn enable_title_defaults_to_the_name_and_may_differ() {
        let d = enable_of("[enable]\n");
        assert_eq!(origin(&d, "enable.title"), Some(Origin::Default));
        let d = enable_of("[enable]\ntitle = \"Demo\"\n");
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        let d = enable_of("[enable]\ntitle = \"Other\"\n");
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        let title = d.fields.iter().find(|f| f.key == "enable.title").unwrap();
        assert_eq!(title.origin, Origin::Override);
        assert_eq!(title.derived.as_deref(), Some("Demo"));
    }

    #[test]
    fn the_enable_symbol_is_derived() {
        let d = enable_of("[enable]\n");
        let symbol = d.fields.iter().find(|f| f.key == "enable.symbol").unwrap();
        assert_eq!(
            (symbol.origin, symbol.value.as_str()),
            (Origin::Derived, "LUNAR_TESTS_DEMO")
        );
    }

    /// What the Rust sources state when they import from each provider of `found`
    /// (provider, file, line) and state nothing else.
    fn imported(found: &[(&str, &str, usize)]) -> SourceFacts {
        SourceFacts {
            imports: found
                .iter()
                .map(|(provider, file, line)| {
                    ((*provider).to_string(), ((*file).to_string(), *line))
                })
                .collect(),
            ..SourceFacts::default()
        }
    }

    #[test]
    fn an_import_is_attributed_to_its_first_site_in_the_order_of_the_paths() {
        use lunar_plugin_api::scan::{Import, ImportFile, ImportSite, Imports, Parsed};

        let site = |line: u32, provider: &str, stock: bool| ImportSite {
            line,
            import: Parsed::Ok {
                value: Import {
                    provider: provider.to_string(),
                    stock,
                    items: Vec::new(),
                },
            },
        };
        let file = |path: &str, imports: Vec<ImportSite>| ImportFile {
            path: path.to_string(),
            bare_externs: Vec::new(),
            imports,
        };
        // The plugin lists the files in walk order, `a/b.rs` before `a.rs`.
        let imports = Imports {
            files: vec![
                file("a/b.rs", vec![site(2, "core/x", false)]),
                file(
                    "a.rs",
                    vec![site(3, "core/x", false), site(4, "walt", true)],
                ),
                file("patches/p.rs", vec![site(1, "core/p", false)]),
            ],
        };
        assert_eq!(
            SourceFacts::imports(&imports),
            std::collections::BTreeMap::from([("core/x".to_string(), ("a.rs".to_string(), 3))])
        );
    }

    #[test]
    fn rust_lunar_is_required_first_by_a_feature_with_rust_sources() {
        let rust = paths(&["main.rs"]);
        let (mut m, text) = manifest("[relations]\nrequires = [\"core/ext\"]\n");
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut m,
            None,
            &SourceFacts::default(),
            Some(&lunar()),
            Some(&text),
            &mut d,
        );
        assert_eq!(m.relations.requires, ["rust/lunar", "core/ext"]);
        assert!(codes(&d).is_empty());
        let (mut m, text) = manifest("[relations]\nrequires = [\"core/ext\", \"rust/lunar\"]\n");
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut m,
            None,
            &SourceFacts::default(),
            Some(&lunar()),
            Some(&text),
            &mut d,
        );
        // Written after another entry, it still takes the first place.
        assert_eq!(m.relations.requires, ["rust/lunar", "core/ext"]);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(9));
        // Removing it as reported leaves the order with a derived provider alike.
        let facts = imported(&[("sched/z", "main.rs", 1)]);
        let order = |written: &str| {
            let (mut m, text) = manifest(written);
            let mut d = Derivation::default();
            requires(
                ID,
                &rust,
                &mut m,
                None,
                &facts,
                Some(&lunar()),
                Some(&text),
                &mut d,
            );
            m.relations.requires
        };
        assert_eq!(
            order("[relations]\nrequires = [\"misc/a\", \"rust/lunar\"]\n"),
            order("[relations]\nrequires = [\"misc/a\"]\n")
        );
        // Without Rust sources (patches/ does not count) a written rust/lunar
        // is an ordinary requirement; nothing is added.
        for files in [paths(&["demo.c"]), paths(&["demo.c", "patches/x.rs"])] {
            let (mut m, text) = manifest("[relations]\nrequires = [\"rust/lunar\"]\n");
            let mut d = Derivation::default();
            requires(
                ID,
                &files,
                &mut m,
                None,
                &SourceFacts::default(),
                Some(&lunar()),
                Some(&text),
                &mut d,
            );
            assert_eq!(m.relations.requires, ["rust/lunar"]);
            assert!(codes(&d).is_empty() && d.fields.is_empty());
            let (mut m, _) = manifest("");
            requires(
                ID,
                &files,
                &mut m,
                None,
                &SourceFacts::default(),
                Some(&lunar()),
                None,
                &mut Derivation::default(),
            );
            assert!(m.relations.requires.is_empty());
        }
        // rust/lunar itself.
        let (mut m, _) = manifest("");
        requires(
            "rust/lunar",
            &rust,
            &mut m,
            None,
            &SourceFacts::default(),
            Some(&lunar()),
            None,
            &mut Derivation::default(),
        );
        assert!(m.relations.requires.is_empty());
    }

    /// A runtime that another feature provides, with other names.
    fn other_runtime() -> Runtime {
        let mut runtime = lunar();
        runtime.feature = "core/rt".to_string();
        runtime.declared.crates = vec!["rt".to_string(), "rt_core".to_string()];
        runtime.declared.ctypes_prefix = "::rt::ffi".to_string();
        runtime.declared.ext_feature = "core/areas".to_string();
        runtime
    }

    #[test]
    fn the_runtime_names_the_provider_and_the_extension_feature() {
        let rust = paths(&["main.rs"]);
        let runtime = other_runtime();
        let derive = |id: &str, runtime: Option<&Runtime>| {
            let (mut m, text) = manifest(
                "[relations]\nrequires = [\"rust/lunar\", \"core/rt\"]\n\n[ext]\ntask = { size = 8 }\n",
            );
            let mut d = Derivation::default();
            requires(
                id,
                &rust,
                &mut m,
                None,
                &SourceFacts::default(),
                runtime,
                Some(&text),
                &mut d,
            );
            m.relations.requires
        };
        // The provider first, then the extension feature; rust/lunar is only
        // a written entry now.
        assert_eq!(
            derive(ID, Some(&runtime)),
            ["core/rt", "core/areas", "rust/lunar"]
        );
        // Without a runtime nothing is derived.
        assert_eq!(derive(ID, None), ["rust/lunar", "core/rt"]);
        // The crates the Rust links and the bindgen prefix are the runtime's.
        let mut spec = BuildSpec::default();
        let mut d = Derivation::default();
        build(
            ID,
            &rust,
            &mut spec,
            None,
            &SourceFacts::default(),
            Some(&runtime),
            &mut d,
        );
        assert_eq!(spec.links, ["rt", "rt_core"]);
        assert_eq!(spec.ctypes_prefix.as_deref(), Some("::rt::ffi"));
        let mut spec = BuildSpec::default();
        build(
            "core/rt",
            &rust,
            &mut spec,
            None,
            &SourceFacts::default(),
            Some(&runtime),
            &mut d,
        );
        assert!(spec.links.is_empty());
        let mut spec = BuildSpec::default();
        build(
            ID,
            &rust,
            &mut spec,
            None,
            &SourceFacts::default(),
            None,
            &mut d,
        );
        assert!(spec.links.is_empty());
        assert_eq!(spec.ctypes_prefix, None);
    }

    #[test]
    fn imports_contributions_and_ext_are_required_after_rust_lunar() {
        let rust = paths(&["main.rs", "ffi/mod.rs"]);
        let facts = imported(&[
            ("sched/z", "ffi/mod.rs", 1),
            ("tests/demo", "ffi/mod.rs", 5),
            ("core/opt", "ffi/mod.rs", 13),
        ]);
        assert_eq!(
            facts.imports.keys().collect::<Vec<_>>(),
            ["core/opt", "sched/z", "tests/demo"]
        );
        let build = BuildSpec::parse(
            "[[contribute]]\nhost = \"core/host\"\nobject = \"h\"\nsources = [\"c.c\"]\nwhen = \"enable\"\n",
        )
        .unwrap();
        let written = "[relations]\nrequires = [\"misc/a\", \"sched/z\"]\noptional = [\"core/opt\"]\n\n[ext]\ntask = { size = 8 }\n";
        let (mut m, text) = manifest(written);
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut m,
            Some(&build),
            &facts,
            Some(&lunar()),
            Some(&text),
            &mut d,
        );
        // rust/lunar, the derived entries in ID order, then the written rest.
        assert_eq!(
            m.relations.requires,
            ["rust/lunar", "core/ext", "core/host", "sched/z", "misc/a"]
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert!(
            d.problems[0]
                .message
                .contains("relations.requires: sched/z"),
            "{:?}",
            d.problems
        );
        assert_eq!(d.problems[0].line, Some(9));
        let from: Vec<String> = d
            .fields
            .iter()
            .filter(|f| f.key == "relations.requires")
            .map(|f| format!("{} {}", f.value, f.from))
            .collect();
        assert_eq!(
            from,
            [
                "rust/lunar Rust sources of the feature",
                "core/ext [ext] of manifest.toml",
                "core/host contribute.host of build.toml",
                "sched/z ffi/mod.rs:1"
            ]
        );
        // Left out, the same list.
        let (mut left_out, _) = manifest(&written.replace("\"sched/z\"", "").replace(", ]", "]"));
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut left_out,
            Some(&build),
            &facts,
            Some(&lunar()),
            None,
            &mut d,
        );
        assert_eq!(left_out.relations.requires, m.relations.requires);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
    }

    #[test]
    fn facades_in_use_are_required_after_imports_and_before_host_and_ext() {
        let rust = paths(&["main.rs", "ffi/mod.rs"]);
        let mut facts = imported(&[("core/state", "ffi/mod.rs", 1)]);
        let used = [
            ("core/ctx", "main.rs", 4),
            ("core/ext", "main.rs", 5),
            ("core/opt", "main.rs", 6),
            ("core/state", "main.rs", 7),
            ("core/stats", "main.rs", 8),
        ];
        for (provider, file, line) in used {
            facts
                .facades
                .insert(provider.to_string(), (file.to_string(), line));
        }
        let written = "[relations]\nrequires = [\"core/stats\"]\noptional = [\"core/opt\"]\n\n[ext]\ntask = { size = 8 }\n";
        let (mut m, text) = manifest(written);
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut m,
            None,
            &facts,
            Some(&lunar()),
            Some(&text),
            &mut d,
        );
        // An optional facade stays optional; the written one is redundant.
        assert_eq!(
            m.relations.requires,
            [
                "rust/lunar",
                "core/ctx",
                "core/ext",
                "core/state",
                "core/stats"
            ]
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert!(
            d.problems[0]
                .message
                .contains("relations.requires: core/stats"),
            "{:?}",
            d.problems
        );
        // An import comes first, and [ext] overrides the facade.
        let from: Vec<String> = d
            .fields
            .iter()
            .filter(|f| f.key == "relations.requires")
            .map(|f| format!("{} {}", f.value, f.from))
            .collect();
        assert_eq!(
            from,
            [
                "rust/lunar Rust sources of the feature",
                "core/ctx main.rs:4",
                "core/ext [ext] of manifest.toml",
                "core/state ffi/mod.rs:1",
                "core/stats main.rs:8"
            ]
        );
    }

    #[test]
    fn redundant_keys_are_reported_at_their_own_line() {
        // A comment that quotes rust/lunar above the array: the element's line.
        let rust = paths(&["main.rs"]);
        let (mut m, text) = manifest(
            "[relations]\n# Use \"rust/lunar\" for support.\nrequires = [\n  \"core/ext\",\n  \"rust/lunar\",\n]\n",
        );
        let mut d = Derivation::default();
        requires(
            ID,
            &rust,
            &mut m,
            None,
            &SourceFacts::default(),
            Some(&lunar()),
            Some(&text),
            &mut d,
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(12));
        // An array of tables: its first header.
        let tables = "# The object.\n[[object]]\nname = \"demo\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n";
        let (_, d) = build_of(&["main.rs"], tables);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(2));
        // A parameter key after a comment that names it.
        let (mut m, text) = manifest(
            "[params]\nlevel = {\n  # type = \"int\" is derived\n  default = 1,\n  type = \"int\",\n}\n",
        );
        let decls = vec![(
            "demo.c".to_string(),
            Some("demo".to_string()),
            declared("level", ParamType::Int, 0o644, 7),
        )];
        let mut d = Derivation::default();
        params(
            ID,
            &mut m,
            &["demo".to_string()],
            &decls,
            Some(&text),
            &mut d,
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(12));
    }

    fn build_of(files: &[&str], text: &str) -> (BuildSpec, Derivation) {
        build_with(files, text, &SourceFacts::default())
    }

    fn build_with(files: &[&str], text: &str, facts: &SourceFacts) -> (BuildSpec, Derivation) {
        let mut spec = BuildSpec::parse(text).unwrap();
        let mut d = Derivation::default();
        build(
            ID,
            &paths(files),
            &mut spec,
            Some(text),
            facts,
            Some(&lunar()),
            &mut d,
        );
        (spec, d)
    }

    #[test]
    fn a_rust_root_object_is_named_by_its_module_macro() {
        let named = |path: &str, name: &str, line| ModuleFile {
            path: path.into(),
            lunar_name: Some(ModuleName {
                name: name.into(),
                line,
            }),
            stated: StatedModinfo::default(),
        };
        let modules = RustModules {
            files: vec![
                named("deep/ffi/main.rs", "too_deep", 1),
                named("ffi/main.rs", "not_a_root", 1),
                named("main.rs", "lunar_x", 3),
            ],
        };
        let facts = SourceFacts {
            module_names: SourceFacts::module_names(&modules),
            ..SourceFacts::default()
        };
        assert_eq!(
            facts.module_names.keys().collect::<Vec<_>>(),
            ["ffi/main.rs", "main.rs"]
        );
        let files = ["main.rs", "ffi/mod.rs"];
        // Left out: the object takes the module name, not the directory's.
        let (spec, d) = build_with(&files, "", &facts);
        assert_eq!(spec.object_names().collect::<Vec<_>>(), ["lunar_x"]);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        let object = d.fields.iter().find(|f| f.key == "object").unwrap();
        assert_eq!(object.value, "lunar_x (main.rs)");
        assert!(object.from.to_string().contains("main.rs:3"), "{object:?}");
        // Written alike or otherwise; without the macro name, the directory name.
        let written =
            "object = [{ name = \"lunar_x\", sources = [\"main.rs\"], when = \"enable\" }]\n";
        let (_, d) = build_with(&files, written, &facts);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        let (_, d) = build_with(&files, &written.replace("lunar_x", "other"), &facts);
        assert_eq!(codes(&d), [codes::E_DERIVED]);
        assert!(
            d.problems[0].message.contains("module name of main.rs"),
            "{:?}",
            d.problems
        );
        // So with glue, another source order or more sources too.
        for other in [
            "object = [{ name = \"other\", sources = [\"main.rs\"], when = \"enable\", glue = true }]\n",
            "object = [{ name = \"other\", sources = [\"x.c\", \"main.rs\"], when = \"enable\" }]\n",
        ] {
            let (_, d) = build_with(&["main.rs", "ffi/mod.rs", "x.c"], other, &facts);
            assert_eq!(codes(&d), [codes::E_DERIVED], "{other}");
        }
        let (spec, d) = build_of(&files, "");
        assert_eq!(spec.object_names().collect::<Vec<_>>(), ["demo"]);
        assert!(codes(&d).is_empty());
        // A C root keeps the directory name, and a written C name overrides it.
        let (_, d) = build_with(
            &["demo.c"],
            "object = [{ name = \"other\", sources = [\"demo.c\"], when = \"enable\" }]\n",
            &facts,
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(origin(&d, "object"), Some(Origin::Override));
    }

    #[test]
    fn the_bindgen_input_is_the_one_ffi_bindings_header() {
        let files = [
            "ffi/bindings.h",
            "ffi/mod.rs",
            "main.rs",
            "patches/a/ffi/bindings.h",
        ];
        let header = |spec: &BuildSpec| {
            spec.rust
                .as_ref()
                .and_then(|r| r.bindgen.as_ref())
                .map(|b| b.header.clone())
        };
        // Left out: bindgen runs on ffi/bindings.h without a [rust.bindgen] table.
        let (spec, d) = build_of(&files, "");
        assert_eq!(header(&spec).as_deref(), Some("ffi/bindings.h"));
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(origin(&d, "rust.bindgen.header"), Some(Origin::Derived));
        // Written alike, otherwise, or without the file.
        let (_, d) = build_of(
            &files,
            "[rust]\nbindgen = { header = \"ffi/bindings.h\" }\n",
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(2));
        let (_, d) = build_of(&files, "[rust]\nbindgen = { header = \"ffi/x.h\" }\n");
        assert_eq!(codes(&d), [codes::E_DERIVED]);
        let (spec, d) = build_of(
            &["ffi/mod.rs", "main.rs"],
            "[rust]\nbindgen = { header = \"ffi/x.h\" }\n",
        );
        assert_eq!(codes(&d), [codes::E_DERIVED]);
        assert!(
            d.problems[0].message.contains("which it does not have"),
            "{:?}",
            d.problems
        );
        assert_eq!(header(&spec).as_deref(), Some("ffi/x.h"));
        let (_, d) = build_of(
            &["ffi/mod.rs", "main.rs"],
            "[rust]\nbindgen = { functions = [\"f\"] }\n",
        );
        assert_eq!(codes(&d), [codes::E_LAYOUT]);
        // Two inputs; a feature without Rust has none.
        let (_, d) = build_of(&["ffi/bindings.h", "m/ffi/bindings.h", "main.rs"], "");
        assert_eq!(codes(&d), [codes::E_LAYOUT]);
        let (spec, d) = build_of(&["ffi/bindings.h", "demo.c"], "");
        assert_eq!(header(&spec), None);
        assert!(codes(&d).is_empty());
    }

    #[test]
    fn objects_left_out_written_alike_or_otherwise() {
        let (spec, d) = build_of(&["main.rs"], "");
        assert!(spec.derived_objects && !spec.links.is_empty());
        assert_eq!(
            spec.object[0].get_ref(),
            &plain_object("demo", vec!["main.rs".into()])
        );
        assert_eq!(origin(&d, "object"), Some(Origin::Derived));
        let one =
            "object = [\n  { name = \"demo\", sources = [\"main.rs\"], when = \"enable\" },\n]\n";
        let (_, d) = build_of(&["main.rs"], one);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert_eq!(d.problems[0].line, Some(1));
        // Another object name for the same source: an override (whitelisted).
        let (_, d) = build_of(&["main.rs"], &one.replace("\"demo\"", "\"lunar_demo\""));
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(origin(&d, "object"), Some(Origin::Override));
        // Other than the rule gives (another `when`, glue, fewer sources than
        // the directory has): the list is not derived at all.
        for other in [one.replace("\"enable\"", "\"memcg\""), one.to_string()] {
            let (_, d) = build_of(&["main.rs", "extra.c"], &other);
            assert!(
                codes(&d).is_empty() && d.fields.is_empty(),
                "{:?}",
                d.problems
            );
        }
    }

    #[test]
    fn module_objects_out_of_name_order_need_modules() {
        let files = ["a/main.rs", "b/b.c"];
        let (spec, _) = build_of(&files, "modules = [\"b\", \"a\"]\n");
        let names: Vec<&str> = spec
            .object
            .iter()
            .map(|o| o.get_ref().name.as_str())
            .collect();
        assert_eq!(names, ["b", "a"]);
        let written = "object = [\n  { name = \"b\", sources = [\"b/b.c\"], when = \"enable\" },\n  { name = \"a\", sources = [\"a/main.rs\"], when = \"enable\" },\n]\n";
        let (_, d) = build_of(&files, written);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        assert!(
            d.problems[0].message.contains("modules = [\"b\", \"a\"]"),
            "{}",
            d.problems[0].message
        );
        let (_, d) = build_of(&files, &format!("modules = [\"a\", \"b\"]\n{written}"));
        assert!(codes(&d).contains(&codes::E_LAYOUT), "{:?}", d.problems);
        let (_, d) = build_of(&files, "modules = [\"a\"]\n");
        assert_eq!(codes(&d), [codes::E_LAYOUT]);
    }

    #[test]
    fn module_objects_under_other_names_override_the_directory_names() {
        let files = ["a/a.c", "b/b.c"];
        let written = "object = [\n  { name = \"custom_b\", sources = [\"b/b.c\"], when = \"enable\" },\n  { name = \"custom_a\", sources = [\"a/a.c\"], when = \"enable\" },\n]\n";
        let (_, d) = build_of(&files, written);
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        let object = d.fields.iter().find(|f| f.key == "object").unwrap();
        assert_eq!(object.origin, Origin::Override);
        assert_eq!(object.value, "custom_b (b/b.c); custom_a (a/a.c)");
        assert_eq!(object.derived.as_deref(), Some("b (b/b.c); a (a/a.c)"));
        // One renamed, one not: still an override.
        let (_, d) = build_of(&files, &written.replace("custom_b", "b"));
        assert_eq!(origin(&d, "object"), Some(Origin::Override));
        // Another source than the module directories give: not derived.
        let (_, d) = build_of(&["a/a.c", "b/b.c", "c.c"], &written.replace("b/b.c", "c.c"));
        assert!(
            d.fields.is_empty() && codes(&d).is_empty(),
            "{:?}",
            d.problems
        );
    }

    fn declared(name: &str, kind: ParamType, perm: i64, line: usize) -> Declared {
        Declared {
            name: name.into(),
            kind: Some((kind, false)),
            perm: Some(perm),
            perm_unread: None,
            default: None,
            descriptions: Vec::new(),
            written: String::new(),
            by: "module_param",
            line,
            prefix: None,
            symbol: None,
            conditional: false,
        }
    }

    fn params_of(
        entry: &str,
        decls: Vec<ParamDeclaration>,
        objects: &[&str],
    ) -> (Manifest, Derivation) {
        let (mut m, text) = manifest(&format!("[params]\nlevel = {entry}\n"));
        let objects: Vec<String> = objects.iter().map(|o| o.to_string()).collect();
        let mut d = Derivation::default();
        params(ID, &mut m, &objects, &decls, Some(&text), &mut d);
        (m, d)
    }

    #[test]
    fn a_description_with_a_line_feed_is_compared_as_the_source_decodes_it() {
        let decl = |description: &str| {
            let mut found = declared("level", ParamType::Int, 0o644, 7);
            found.descriptions = vec![description.to_string()];
            vec![("demo.c".to_string(), Some("demo".to_string()), found)]
        };
        let written = r#"{ description = "first\nsecond" }"#;
        let (_, d) = params_of(written, decl("first\nsecond"), &["demo"]);
        assert_eq!(codes(&d), [codes::W_REDUNDANT]);
        // The escaped text is another description.
        let (_, d) = params_of(written, decl("first\\u{a}second"), &["demo"]);
        assert_eq!(codes(&d), [codes::E_DERIVED]);
    }

    #[test]
    fn param_type_perm_and_object_left_out_written_alike_or_otherwise() {
        let decl = || {
            vec![(
                "demo.c".to_string(),
                Some("demo".to_string()),
                declared("level", ParamType::Int, 0o644, 7),
            )]
        };
        let (m, d) = params_of("{ default = 1 }", decl(), &["demo"]);
        let p = m.params["level"].get_ref();
        assert_eq!(
            (p.kind, p.perm, p.object.as_deref()),
            (Some(ParamType::Int), Some(0o644), Some("demo"))
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(origin(&d, "params.level.type"), Some(Origin::Derived));
        let (_, d) = params_of(
            "{ default = 1, type = \"int\", perm = 0o644, object = \"demo\" }",
            decl(),
            &["demo"],
        );
        assert_eq!(codes(&d), [codes::W_REDUNDANT; 3]);
        let (_, d) = params_of(
            "{ default = 1, type = \"uint\", perm = 0o600 }",
            decl(),
            &["demo"],
        );
        assert_eq!(codes(&d), [codes::E_DERIVED; 2], "{:?}", d.problems);
        // Another object: its sources declare nothing, so type and perm are
        // not derived either.
        let (_, d) = params_of(
            "{ default = 1, object = \"other\" }",
            decl(),
            &["demo", "other"],
        );
        assert_eq!(codes(&d), [codes::E_DERIVED], "{:?}", d.problems);
        // enum over a number: an override, not a conflict.
        let (_, d) = params_of(
            "{ default = \"1\", type = \"enum\", values = [\"1\", \"2\"] }",
            decl(),
            &["demo"],
        );
        assert!(codes(&d).is_empty(), "{:?}", d.problems);
        assert_eq!(origin(&d, "params.level.type"), Some(Origin::Override));
        // Nothing declares it: nothing is derived, the written values stand.
        let (m, d) = params_of(
            "{ default = 1, type = \"int\", perm = 0o644 }",
            Vec::new(),
            &["demo"],
        );
        assert_eq!(m.params["level"].get_ref().kind, Some(ParamType::Int));
        assert!(codes(&d).is_empty() && origin(&d, "params.level.type").is_none());
    }

    #[test]
    fn modules_get_their_exports_params_and_glue() {
        let files = paths(&["a/main.rs", "b/b.c", "b/x.c"]);
        let (spec, _) = build_of(&["a/main.rs", "b/b.c", "b/x.c"], "");
        let (mut m, _) = manifest("[params]\nlevel = { default = 1 }\n");
        m.params.get_mut("level").unwrap().get_mut().object = Some("b".into());
        let golden =
            golden_exports("0x1\tf_a\t-\tEXPORT_SYMBOL_GPL\t\n0x2\tf_b\t-\tEXPORT_SYMBOL\t\n");
        let modules = modules(&files, &spec, Some(&m), &golden, |path| match path {
            "a/main.rs" => vec!["f_a".into()],
            "b/x.c" => vec!["f_b".into()],
            _ => Vec::new(),
        });
        assert_eq!(modules.len(), 2);
        assert_eq!(
            (modules[0].dir.as_str(), modules[0].entry.as_str()),
            ("a", "a/main.rs")
        );
        assert_eq!(
            modules[0].exports,
            [Export {
                name: "f_a".into(),
                gpl: true
            }]
        );
        assert_eq!(
            modules[1].exports,
            [Export {
                name: "f_b".into(),
                gpl: false
            }]
        );
        assert_eq!(modules[1].params, ["level"]);
        // One object: every export of the golden is its.
        let (spec, _) = build_of(&["main.rs"], "");
        let one = super::modules(&paths(&["main.rs"]), &spec, None, &golden, |_| Vec::new());
        assert_eq!(one[0].exports.len(), 2);
        assert_eq!(one[0].dir, "");
    }

    #[test]
    fn exports_of_listed_sources_outside_the_module_directory_are_attributed() {
        let files = ["a/a.c", "b/b.c", "ffi/export.c"];
        let written = "object = [\n  { name = \"a\", sources = [\"a/a.c\", \"ffi/export.c\"], when = \"enable\" },\n  { name = \"b\", sources = [\"b/b.c\"], when = \"enable\" },\n]\n";
        let (spec, _) = build_of(&files, written);
        let golden = golden_exports("0x1\tfoo\t-\tEXPORT_SYMBOL_GPL\t\n");
        let modules = modules(&paths(&files), &spec, None, &golden, |path| match path {
            "ffi/export.c" => vec!["foo".into()],
            _ => Vec::new(),
        });
        assert_eq!(modules[0].exports, golden);
        assert!(modules[1].exports.is_empty());
        // A part's source counts too.
        let parted = "object = [\n  { name = \"a\", sources = [\"a/a.c\"], when = \"enable\", part = [{ sources = [\"ffi/export.c\"], when = \"enable\" }] },\n  { name = \"b\", sources = [\"b/b.c\"], when = \"enable\" },\n]\n";
        let (spec, _) = build_of(&files, parted);
        let modules = super::modules(&paths(&files), &spec, None, &golden, |path| match path {
            "ffi/export.c" => vec!["foo".into()],
            _ => Vec::new(),
        });
        assert_eq!(modules[0].exports, golden);
        // A file of one module directory that another object lists is that object's.
        let files = ["a/a.c", "a/export.c", "b/b.c"];
        let across = "object = [\n  { name = \"a\", sources = [\"a/a.c\"], when = \"enable\" },\n  { name = \"b\", sources = [\"b/b.c\", \"a/export.c\"], when = \"enable\" },\n]\n";
        let (spec, _) = build_of(&files, across);
        let modules = super::modules(&paths(&files), &spec, None, &golden, |path| match path {
            "a/export.c" => vec!["foo".into()],
            _ => Vec::new(),
        });
        assert!(modules[0].exports.is_empty());
        assert_eq!(modules[1].exports, golden);
    }

    #[test]
    fn the_glue_view_counts_entries_by_kind_and_the_helpers() {
        use super::super::objects::{DerivedEntry, DerivedEntryExt, Helper, ObjectGlue};
        let (mut spec, _) = build_of(
            &["main.rs"],
            "object = [\n  { name = \"one\", sources = [\"main.rs\"], when = \"enable\", glue = true },\n]\n",
        );
        let helper = |name: &str| Helper {
            name: name.into(),
            prototype: format!("void {name}(void)"),
            header: "ffi/one.h".into(),
        };
        spec.object[0].get_mut().derived_glue = Some(ObjectGlue {
            entries: vec![
                DerivedEntry::bare(GlueEntry::Srcu {
                    name: "readers".into(),
                }),
                DerivedEntry::bare(GlueEntry::Srcu {
                    name: "writers".into(),
                }),
            ],
            helpers: vec![helper("a"), helper("b")],
        });
        let (kinds, exports) = object_glue(spec.object[0].get_ref());
        assert_eq!(
            kinds,
            std::collections::BTreeMap::from([("helper".to_string(), 2), ("srcu".into(), 2)])
        );
        assert!(exports.is_empty());
    }

    #[test]
    fn the_entry_is_the_rust_root() {
        let files = ["leaf.rs", "walt.c", "boost.c"];
        let leaf = "object = [\n  { name = \"sched_walt\", sources = [\"walt.c\", \"boost.c\", \"leaf.rs\"], when = \"enable\", glue = true },\n]\n";
        let (spec, _) = build_of(&files, leaf);
        let one = modules(&paths(&files), &spec, None, &[], |_| Vec::new());
        assert_eq!(
            (one[0].entry.as_str(), one[0].dir.as_str()),
            ("leaf.rs", "")
        );
        // Without glue: the main.rs among the sources, else the first one.
        let (spec, _) = build_of(&files, &leaf.replace(", glue = true", ""));
        let one = modules(&paths(&files), &spec, None, &[], |_| Vec::new());
        assert_eq!(one[0].entry, "walt.c");
        let files = ["main.rs", "walt.c", "boost.c"];
        let (spec, _) = build_of(
            &files,
            &leaf
                .replace(", glue = true", "")
                .replace("leaf.rs", "main.rs"),
        );
        let one = modules(&paths(&files), &spec, None, &[], |_| Vec::new());
        assert_eq!(one[0].entry, "main.rs");
        // A C object: its first source, and the directory of that entry.
        let c = "object = [\n  { name = \"x\", sources = [\"m/x.c\", \"common/y.c\"], when = \"enable\" },\n]\n";
        let (spec, _) = build_of(&["m/x.c", "common/y.c"], c);
        let one = modules(&paths(&["m/x.c", "common/y.c"]), &spec, None, &[], |_| {
            Vec::new()
        });
        assert_eq!((one[0].entry.as_str(), one[0].dir.as_str()), ("m/x.c", "m"));
    }

    #[test]
    fn keys_are_found_by_their_parsed_spans() {
        let text = "# type = \"x\" in [enable]\n[enable]\ntitle = \"x\" # type = \"y\"\ntype = \"bool\"\n[other]\ntype = \"int\"\n";
        assert_eq!(key_line(text, &["enable", "type"]), Some(4));
        assert_eq!(key_line(text, &["other", "type"]), Some(6));
        assert_eq!(key_line(text, &["enable", "symbol"]), None);
        let text = "[params]\na = { perm = 0o644, type = \"int\" }\nb = {\n  # type = 1\n  type = \"uint\",\n}\n";
        assert_eq!(key_line(text, &["params", "a", "type"]), Some(2));
        assert_eq!(key_line(text, &["params", "b", "type"]), Some(5));
        assert_eq!(key_line(text, &["params", "b", "perm"]), None);
        // An array of tables: its first header.
        let text = "# object = []\n\n[[object]]\nname = \"a\"\n\n[[object]]\nname = \"b\"\n";
        assert_eq!(key_line(text, &["object"]), Some(3));
        // An element of an array, not a comment that quotes it.
        let text = "[relations]\n# Use \"rust/lunar\" for support.\nrequires = [\n  \"core/ext\",\n  \"rust/lunar\", # \"rust/lunar\"\n]\n";
        assert_eq!(
            element_line(text, &["relations", "requires"], "rust/lunar"),
            Some(5)
        );
        assert_eq!(
            element_line(text, &["relations", "requires"], "core/x"),
            None
        );
        assert_eq!(key_line("not toml = = 1", &["x"]), None);
    }
}
