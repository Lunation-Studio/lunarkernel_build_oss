// SPDX-License-Identifier: Apache-2.0
//! The generate stage of staging: the provider's plugin renders the files
//! that staging generates, and lunar checks every answer before it writes
//! anything.
//!
//! Staging judges each feature in its staged copy first (the native
//! exports and their baselines, the object glue, the trace declarations,
//! the extension layout) and asks once per staging pass: the builtin
//! features and the runtime's extension layout together, the module
//! features together. [`generate`] sends the judged requests to a
//! [`GenerateSource`] (the plugin, or a table or a function in tests) and
//! checks the whole answer: one result for each unit and nothing else; the
//! files it creates are `.gen.c`/`.gen.h` files that do not exist, in the
//! feature's directory or the directory of one of its objects, never below
//! `contrib/` or a nested feature; it appends only to the staged Rust files
//! the request names; the sources it adds are files it creates, at places
//! that exist; the include directories are plain directories of the
//! feature; the extension layout comes only with the runtime unit, its
//! Rust module exactly when the runtime provider is a builtin feature.
//! Only then does staging write, with [`write_feature`] and the runtime
//! writers: a created file never replaces one, and no write follows a
//! link.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use lunar_plugin_api::Stage;
use lunar_plugin_api::generate::{
    FeatureRequest, GENERATE_SCHEMA_VERSION, GENERATE_TEXT_LIMIT, GenerateContext, GenerateMode,
    GenerateRequest, GenerateResult, GenerateUnit, GenerateUnitResult, RuntimeFiles,
    RuntimeRequest,
};

use crate::build::feature::MANIFEST_FILE;
use crate::build::manifest::BuildSpec;
use crate::build::manifest::objects::{
    FFI_BINDINGS, FFI_BINDINGS_OUTPUT, HELPER_BINDGEN_HEADER, stem,
};
use crate::build::manifest::render::CONTRIB_DIR;
use crate::build::rust_runtime::Runtime;
use crate::infra::error::ConfigError;
use crate::infra::generated::BUILD_MARKER;
use crate::infra::report::display_text;
use crate::plugin::provider::ProviderPlugin;

/// Where the answers of the generate stage come from: the provider's
/// plugin ([`ProviderPlugin`]), or a table or a function in tests.
pub trait GenerateSource {
    /// The answer to `context`, unchecked; the source fills in `plugin`
    /// and `run`.
    fn generate(&self, context: GenerateContext) -> Result<GenerateResult>;

    /// The `plugin.hook_failed` error of an answer that breaks the rules.
    fn failed(&self, why: &str) -> anyhow::Error {
        ConfigError::new(format!("the generate hook failed: {why}"))
            .with_code("plugin.hook_failed")
            .into()
    }
}

impl GenerateSource for ProviderPlugin {
    fn generate(&self, context: GenerateContext) -> Result<GenerateResult> {
        self.run_generate(context)
    }

    fn failed(&self, why: &str) -> anyhow::Error {
        self.generate_failed(why)
    }
}

/// A [`GenerateSource`] that answers with a function instead of a plugin,
/// for the tests of what lunar checks.
pub struct StaticGenerate<F: Fn(&GenerateContext) -> GenerateResult>(pub F);

impl<F: Fn(&GenerateContext) -> GenerateResult> GenerateSource for StaticGenerate<F> {
    fn generate(&self, context: GenerateContext) -> Result<GenerateResult> {
        Ok((self.0)(&context))
    }
}

/// The features the runtime's plugin may render for.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    /// The features in the runtime's scope: ID → vendor
    /// ([`crate::kmi::scan::Units::inside`]).
    Units(&'a BTreeMap<String, String>),
    /// Every feature, as of the vendor named (tests).
    All(&'a str),
}

/// What staging generates with: the runtime, the features in its scope and
/// the source of the answers.
#[derive(Clone, Copy)]
pub struct Generator<'a> {
    /// The Rust runtime; `None` when no feature provides it.
    pub runtime: Option<&'a Runtime>,
    pub scope: Scope<'a>,
    /// `None` when no planned feature is in the runtime's scope.
    pub source: Option<&'a dyn GenerateSource>,
}

static NO_UNITS: BTreeMap<String, String> = BTreeMap::new();

impl Generator<'_> {
    /// A build without a runtime: nothing is in scope.
    pub fn none() -> Generator<'static> {
        Generator {
            runtime: None,
            scope: Scope::Units(&NO_UNITS),
            source: None,
        }
    }

    /// The vendor of `id` when it is in scope.
    fn vendor_of(&self, id: &str) -> Option<String> {
        match self.scope {
            Scope::Units(units) => units.get(id).cloned(),
            Scope::All(vendor) => Some(vendor.to_string()),
        }
    }

    /// Whether the feature `id` is the runtime provider.
    pub fn is_provider(&self, id: &str) -> bool {
        self.runtime.is_some_and(|runtime| runtime.is_provider(id))
    }
}

/// Whether `request` asks for nothing: such a feature has no unit.
pub fn is_empty(request: &FeatureRequest) -> bool {
    request.native.is_empty()
        && request.glue.is_empty()
        && request.helper_header.is_none()
        && request.traces.is_empty()
}

/// One staged feature with something to generate.
pub struct FeatureUnit<'a> {
    pub id: &'a str,
    /// Its staged directory.
    pub dir: &'a Path,
    /// Its build description as staged, before anything is generated.
    pub spec: &'a BuildSpec,
    pub request: FeatureRequest,
}

/// The runtime unit: the extension layout of the build.
pub struct RuntimeUnit {
    pub request: RuntimeRequest,
    /// The layout module that the answer's `ext_layout_rs` replaces, when
    /// the runtime provider is a builtin feature of the build.
    pub module: Option<LayoutModule>,
}

/// The layout module of the builtin runtime provider: the file at its
/// `ext_layout` in its staged directory, which the plugin's
/// `ext_layout_rs` replaces.
#[derive(Debug, Clone)]
pub struct LayoutModule {
    /// The provider's staged directory.
    pub dir: PathBuf,
    /// Its `ext_layout`, relative to `dir`.
    pub path: String,
}

impl LayoutModule {
    /// The file that the layout module replaces, or why the plugin may not
    /// replace it. The rules of a file that a feature unit appends to hold:
    /// a regular file of the provider's own staged sources, not below
    /// `contrib/` or a nested feature, neither generated nor a binding file.
    pub fn target(&self) -> Result<PathBuf, String> {
        let path = self.path.as_str();
        let parts = parts(path)?;
        let leaf = parts.last().expect("a path has a part");
        if generated_or_binding(leaf) {
            return Err(format!("{path:?}, which is generated or a binding file"));
        }
        if let Some(why) = outside_feature(&self.dir, &parts) {
            return Err(format!("{path:?}: {why}"));
        }
        let target = self.dir.join(path);
        match target.symlink_metadata() {
            Ok(meta) if meta.file_type().is_file() => Ok(target),
            _ => Err(format!(
                "{path:?}, which is not a regular file of the provider's staged sources"
            )),
        }
    }
}

/// The checked answer of one generate call.
#[derive(Debug, Default)]
pub struct Answers {
    /// One per feature unit, in the order they were given.
    pub features: Vec<GenerateUnitResult>,
    /// The layout files, when there is a runtime unit.
    pub runtime: Option<RuntimeFiles>,
}

/// Asks `generator` for the units of one staging pass in `mode` and checks
/// the whole answer. An empty request skips the plugin.
pub fn generate(
    generator: &Generator<'_>,
    mode: GenerateMode,
    features: &[FeatureUnit<'_>],
    runtime: Option<&RuntimeUnit>,
) -> Result<Answers> {
    if features.is_empty() && runtime.is_none() {
        return Ok(Answers::default());
    }
    let mut units = Vec::new();
    for feature in features {
        // Only a feature in scope may be judged to have a request: the
        // facts of the others are complete and empty.
        let Some(vendor) = generator.vendor_of(feature.id) else {
            bail!(
                "lunar bug: feature {} is outside the Rust runtime's scope but has generated sources to render",
                feature.id
            );
        };
        units.push(GenerateUnit {
            id: feature.id.to_string(),
            vendor,
            request: GenerateRequest::Feature(feature.request.clone()),
        });
    }
    let provider = generator.runtime;
    if let Some(unit) = runtime {
        let Some(provider) = provider else {
            bail!("lunar bug: the extension layout is generated without a Rust runtime");
        };
        units.push(GenerateUnit {
            id: provider.feature.clone(),
            vendor: provider.vendor.clone(),
            request: GenerateRequest::Runtime(unit.request.clone()),
        });
    }
    let (Some(source), Some(provider)) = (generator.source, provider) else {
        // The provider's plugin is set up when a planned feature is in the
        // runtime's scope; a plan that asks only for the extension layout
        // has none there, but its ext_feature names one outside it.
        if let (true, Some(provider)) = (features.is_empty(), provider) {
            let ext = &provider.declared.ext_feature;
            return Err(ConfigError::new(format!(
                "{} the plan has {ext}, the extension feature that the Rust runtime provider {} names, but {ext} is outside the runtime's scope, so plugin {} cannot render the extension layout",
                crate::build::problem::codes::E_VENDOR,
                provider.feature,
                provider.declared.plugin
            ))
            .with_hint(format!(
                "make {ext} a feature of vendor {}, or of a vendor that requires it directly",
                provider.vendor
            ))
            .into());
        }
        bail!(
            "lunar bug: {} has generated sources to render, but the build has no plugin of the Rust runtime",
            units[0].id
        );
    };
    let context = GenerateContext {
        schema_version: GENERATE_SCHEMA_VERSION,
        stage: Stage::Generate,
        runtime: provider.scan_runtime(),
        marker: BUILD_MARKER.to_string(),
        mode,
        units,
        ..GenerateContext::default()
    };
    let result = source.generate(context.clone())?;
    check(&context, features, runtime, result).map_err(|why| source.failed(&why))
}

/// Checks `result` against the units of `context` (feature units
/// `features`, then the runtime unit `runtime`): the answers in unit order,
/// or why the answer breaks the rules.
fn check(
    context: &GenerateContext,
    features: &[FeatureUnit<'_>],
    runtime: Option<&RuntimeUnit>,
    result: GenerateResult,
) -> Result<Answers, String> {
    if result.schema_version != GENERATE_SCHEMA_VERSION {
        return Err(format!(
            "its result has schema_version {}; lunar reads {GENERATE_SCHEMA_VERSION}",
            result.schema_version
        ));
    }
    let mut answers = reconcile(context, result)?;
    for answer in &answers {
        if let Some(failure) = &answer.failure {
            return Err(format!(
                "it could not render {} ({:?}): {}",
                answer.id,
                failure.kind,
                display_text(&failure.chain.join(": "))
            ));
        }
        texts(answer)?;
    }
    let layout = match runtime {
        Some(unit) => {
            let answer = answers.pop().expect("the runtime unit is the last");
            Some(check_runtime(&answer, unit)?)
        }
        None => None,
    };
    for (feature, answer) in features.iter().zip(&answers) {
        check_feature(feature, answer).map_err(|why| format!("{}: {why}", feature.id))?;
    }
    Ok(Answers {
        features: answers,
        runtime: layout,
    })
}

/// The results of `result` in the order of the units of `context`: exactly
/// one per unit. A feature ID that names two units (the runtime
/// provider's own unit and the runtime unit) has two results, and the one
/// with the layout files answers the runtime unit.
fn reconcile(
    context: &GenerateContext,
    result: GenerateResult,
) -> Result<Vec<GenerateUnitResult>, String> {
    let mut by_id: BTreeMap<String, Vec<GenerateUnitResult>> = BTreeMap::new();
    for unit in result.units {
        if !context.units.iter().any(|asked| asked.id == unit.id) {
            return Err(format!(
                "its result has unit {:?}, which lunar did not ask for",
                unit.id
            ));
        }
        by_id.entry(unit.id.clone()).or_default().push(unit);
    }
    let mut ordered = Vec::new();
    for asked in &context.units {
        let wanted = context.units.iter().filter(|u| u.id == asked.id).count();
        let found = by_id.get_mut(&asked.id).map_or(0, |found| found.len());
        if found != wanted
            && ordered
                .iter()
                .all(|o: &GenerateUnitResult| o.id != asked.id)
        {
            return Err(format!(
                "its result has {found} entries for unit {}, which lunar asked for {wanted} time(s)",
                asked.id
            ));
        }
        let found = by_id.get_mut(&asked.id).expect("counted above");
        let position = if wanted == 1 {
            0
        } else {
            let layout = matches!(asked.request, GenerateRequest::Runtime(_));
            let matching: Vec<usize> = found
                .iter()
                .enumerate()
                .filter(|(_, unit)| unit.runtime.is_some() == layout)
                .map(|(i, _)| i)
                .collect();
            match matching[..] {
                [one] => one,
                _ => {
                    return Err(format!(
                        "its result does not tell the feature unit {0} from the runtime unit {0}: exactly one of its entries has the layout files",
                        asked.id
                    ));
                }
            }
        };
        ordered.push(found.remove(position));
    }
    Ok(ordered)
}

/// Every text of `answer` is within [`GENERATE_TEXT_LIMIT`] and has no NUL.
fn texts(answer: &GenerateUnitResult) -> Result<(), String> {
    let mut all: Vec<(String, &str)> = Vec::new();
    for file in answer.files.iter().chain(&answer.append) {
        all.push(("a path".to_string(), &file.path));
        all.push((format!("{:?}", file.path), &file.text));
    }
    for member in &answer.members {
        all.push(("an object".to_string(), &member.object));
        all.push(("a member".to_string(), &member.file));
    }
    for dir in &answer.flags.local_include_dirs {
        all.push(("an include directory".to_string(), dir));
    }
    if let Some(runtime) = &answer.runtime {
        all.push(("ext_layout_h".to_string(), &runtime.ext_layout_h));
        if let Some(rust) = &runtime.ext_layout_rs {
            all.push(("ext_layout_rs".to_string(), rust));
        }
    }
    for (what, text) in all {
        if text.len() > GENERATE_TEXT_LIMIT {
            return Err(format!(
                "unit {}: {what} is longer than {GENERATE_TEXT_LIMIT} bytes",
                answer.id
            ));
        }
        if text.contains('\0') {
            return Err(format!("unit {}: {what} has a NUL byte", answer.id));
        }
    }
    Ok(())
}

/// The layout files of the runtime unit `unit`: the C
/// header, and the Rust module exactly when the provider is builtin, to a
/// layout module that the plugin may replace.
fn check_runtime(answer: &GenerateUnitResult, unit: &RuntimeUnit) -> Result<RuntimeFiles, String> {
    let request = &unit.request;
    let what = format!("the runtime unit {}", answer.id);
    if !answer.files.is_empty()
        || !answer.append.is_empty()
        || !answer.members.is_empty()
        || !answer.flags.local_include_dirs.is_empty()
    {
        return Err(format!(
            "{what} has files, appends, members or flags; it answers the layout files only"
        ));
    }
    let Some(files) = &answer.runtime else {
        return Err(format!("{what} has no layout files"));
    };
    if files.ext_layout_h.is_empty() {
        return Err(format!("{what} has an empty ext_layout_h"));
    }
    match (&files.ext_layout_rs, request.provider_builtin) {
        (None, true) => Err(format!(
            "{what} has no ext_layout_rs, but the runtime provider is a builtin feature of this build"
        )),
        (Some(_), false) => Err(format!(
            "{what} has an ext_layout_rs, but the runtime provider is no builtin feature of this build"
        )),
        (Some(_), true) => match &unit.module {
            Some(module) => module
                .target()
                .map(|_| files.clone())
                .map_err(|why| format!("{what} has an ext_layout_rs for {why}")),
            None => Ok(files.clone()),
        },
        (None, false) => Ok(files.clone()),
    }
}

/// Whether the file named `leaf` is generated (`.gen.`) or one of the
/// binding files: lunar never writes into either.
fn generated_or_binding(leaf: &str) -> bool {
    leaf.contains(".gen.") || matches!(leaf, FFI_BINDINGS | FFI_BINDINGS_OUTPUT)
}

/// Whether `leaf` is the name of a file the plugin may create:
/// `[A-Za-z0-9_.-]+` and `.gen.c` or `.gen.h`.
fn generated_leaf(leaf: &str) -> bool {
    let stem = leaf
        .strip_suffix(".gen.c")
        .or_else(|| leaf.strip_suffix(".gen.h"));
    stem.is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    })
}

/// The parts of the relative path `path`, or why it is not one: absolute,
/// with an empty, `.` or `..` part.
fn parts(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<&str> = path.split('/').collect();
    if path.starts_with('/')
        || parts
            .iter()
            .any(|part| part.is_empty() || matches!(*part, "." | ".."))
    {
        return Err(format!("{path:?} is not a relative path of plain parts"));
    }
    Ok(parts)
}

/// Why the feature path `parts` (in the staged directory `dir`) is below
/// `contrib/` or a nested feature.
fn outside_feature(dir: &Path, parts: &[&str]) -> Option<String> {
    if parts.first() == Some(&CONTRIB_DIR) && parts.len() > 1 {
        return Some(format!("it is below {CONTRIB_DIR}/"));
    }
    let mut at = dir.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        if at.join(MANIFEST_FILE).symlink_metadata().is_ok() {
            return Some(format!(
                "it is below the nested feature {}",
                at.strip_prefix(dir).unwrap_or(&at).display()
            ));
        }
    }
    None
}

/// Checks the answer of one feature unit.
fn check_feature(feature: &FeatureUnit<'_>, answer: &GenerateUnitResult) -> Result<(), String> {
    let spec = feature.spec;
    let request = &feature.request;
    if answer.runtime.is_some() {
        return Err("a feature unit has layout files".to_string());
    }
    let objects: Vec<&str> = spec
        .object
        .iter()
        .map(|o| o.get_ref().name.as_str())
        .collect();
    // Check the paths of the files the answer creates.
    let dirs: BTreeSet<&str> = std::iter::once("")
        .chain(
            objects
                .iter()
                .map(|name| name.rsplit_once('/').map_or("", |(d, _)| d)),
        )
        .collect();
    let existing: Vec<(&str, &str)> = spec
        .object
        .iter()
        .map(toml::Spanned::get_ref)
        .flat_map(|object| {
            object
                .all_sources()
                .map(move |source| (object.name.as_str(), source.as_str()))
        })
        .collect();
    let mut created = BTreeSet::new();
    for file in &answer.files {
        let path = file.path.as_str();
        let parts = parts(path)?;
        let (leaf, dir) = parts.split_last().expect("a path has a part");
        if !generated_leaf(leaf) {
            return Err(format!(
                "it creates {path:?}, but a created file is named [A-Za-z0-9_.-]+.gen.c or .gen.h"
            ));
        }
        let dir = dir.join("/");
        if !dirs.contains(dir.as_str()) {
            return Err(format!(
                "it creates {path:?}, but a created file is in the feature's directory or the directory of one of its objects"
            ));
        }
        if let Some(why) = outside_feature(feature.dir, &parts) {
            return Err(format!("it creates {path:?}, but {why}"));
        }
        // Checked here so that no write fails after another one: the
        // directory is a directory, never a link, and the name is free.
        let is_dir = feature
            .dir
            .join(&dir)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir());
        if !is_dir {
            return Err(format!(
                "it creates {path:?}, but its directory is not a directory of the staged feature"
            ));
        }
        match feature.dir.join(path).symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(format!("it creates {path:?}, which exists")),
            Err(error) => {
                return Err(format!(
                    "it creates {path:?}, but lunar cannot check that it does not exist: {error}"
                ));
            }
        }
        if spec.flags.generated.iter().any(|g| g == path) {
            return Err(format!(
                "it creates {path:?}, which the build tool's embed stage writes"
            ));
        }
        if !created.insert(path) {
            return Err(format!("it creates {path:?} twice"));
        }
        // A created unit compiles to an object no source of the
        // feature compiles to.
        if let Some((object, source)) = existing
            .iter()
            .find(|(_, source)| path.ends_with(".gen.c") && stem(source) == stem(path))
        {
            return Err(format!(
                "it creates {path:?}, but the source {source:?} of object {object:?} has its stem"
            ));
        }
    }
    if request.helper_header.is_some() && !created.contains(HELPER_BINDGEN_HEADER) {
        return Err(format!(
            "it does not create {HELPER_BINDGEN_HEADER}, which the feature's bindgen reads"
        ));
    }
    // The staged files the answer may append to.
    let named: BTreeSet<&str> = request
        .native
        .iter()
        .map(|native| native.root.as_str())
        .chain(request.traces.iter().map(|trace| trace.path.as_str()))
        .collect();
    for suffix in &answer.append {
        let path = suffix.path.as_str();
        if !named.contains(path) {
            return Err(format!(
                "it appends to {path:?}, which the request does not name"
            ));
        }
        let parts = parts(path)?;
        let leaf = parts.last().expect("a path has a part");
        if generated_or_binding(leaf) {
            return Err(format!(
                "it appends to {path:?}, which is generated or a binding file"
            ));
        }
        if let Some(why) = outside_feature(feature.dir, &parts) {
            return Err(format!("it appends to {path:?}, but {why}"));
        }
        match feature.dir.join(path).symlink_metadata() {
            Ok(meta) if meta.file_type().is_file() => {}
            _ => {
                return Err(format!(
                    "it appends to {path:?}, which is not a regular file of the staged feature"
                ));
            }
        }
    }
    // The objects that may take generated sources.
    let mut sources: BTreeMap<&str, usize> = BTreeMap::new();
    for object in spec.object.iter().map(|o| o.get_ref()) {
        sources
            .entry(object.name.as_str())
            .or_insert(object.sources.len());
    }
    let mut added = BTreeSet::new();
    for member in &answer.members {
        let Some(len) = sources.get_mut(member.object.as_str()) else {
            return Err(format!(
                "it adds {:?} to object {:?}, which the feature does not have",
                member.file, member.object
            ));
        };
        if !member.file.ends_with(".gen.c") || !created.contains(member.file.as_str()) {
            return Err(format!(
                "it adds {:?} to object {:?}, but a member is a .gen.c file it creates",
                member.file, member.object
            ));
        }
        if !added.insert(member.file.as_str()) {
            return Err(format!("it adds {:?} twice", member.file));
        }
        if member.index as usize > *len {
            return Err(format!(
                "it adds {:?} to object {:?} at {}, but the object has {} sources then",
                member.file, member.object, member.index, len
            ));
        }
        *len += 1;
    }
    // Include directories must exist and use plain path components.
    for dir in &answer.flags.local_include_dirs {
        let plain = dir == "."
            || dir.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            });
        // The parts leave out every character that make or a shell
        // would read as more than text (what `make_unsafe` and a
        // whitespace check look for), so neither is needed.
        if !plain {
            return Err(format!(
                "it adds the include directory {dir:?}, but one is `.` or [A-Za-z0-9_-] parts"
            ));
        }
        let is_dir = feature
            .dir
            .join(dir)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir());
        if !is_dir {
            return Err(format!(
                "it adds the include directory {dir:?}, which is not a directory of the feature"
            ));
        }
    }
    Ok(())
}

/// The `.gen.c` files that generate added to the objects of a staged
/// feature, by object, in the order of the answer.
pub type Members = BTreeMap<String, Vec<String>>;

/// Writes the checked answer `answer` of the feature staged in `dir`, whose
/// build description `build` takes the members and include directories:
/// the created files (never over an existing one), the suffixes (never
/// through a link), the members in order and the include directories it
/// lacks. Returns the members it added.
pub fn write_feature(
    dir: &Path,
    build: &mut BuildSpec,
    answer: &GenerateUnitResult,
) -> Result<Members> {
    for file in &answer.files {
        create_new(&dir.join(&file.path), &file.text)
            .with_context(|| format!("cannot write the generated file {}", file.path))?;
    }
    for suffix in &answer.append {
        let path = dir.join(&suffix.path);
        OpenOptions::new()
            .append(true)
            .custom_flags(crate::plugin::tree::no_follow())
            .open(&path)
            .and_then(|mut file| file.write_all(suffix.text.as_bytes()))
            .with_context(|| format!("cannot append to {}", path.display()))?;
    }
    let mut members = Members::new();
    for member in &answer.members {
        members
            .entry(member.object.clone())
            .or_default()
            .push(member.file.clone());
        let object = build
            .object
            .iter_mut()
            .map(toml::Spanned::get_mut)
            .find(|object| object.name == member.object)
            .expect("checked: the feature has the object");
        object
            .sources
            .insert(member.index as usize, member.file.clone());
    }
    for include in &answer.flags.local_include_dirs {
        if !build.flags.local_include_dirs.contains(include) {
            build.flags.local_include_dirs.push(include.clone());
        }
    }
    Ok(members)
}

/// Creates `path` with `text`; an existing file or link is an error.
fn create_new(path: &Path, text: &str) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// Writes the extension layout header `text` at `path` in the kernel tree,
/// which must not exist.
pub fn write_layout_header(path: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(path.parent().expect("a file in include/lunar"))?;
    create_new(path, text).with_context(|| format!("cannot write {}", path.display()))
}

/// Replaces the committed layout module at `path` of the staged runtime
/// provider with `text`; `path` is a regular file, never followed.
pub fn write_layout_rust(path: &Path, text: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(crate::plugin::tree::no_follow())
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The layout module of the builtin runtime provider staged below `root`
/// (the kernel tree's `lunar/`).
pub fn layout_module(root: &Path, runtime: &Runtime) -> LayoutModule {
    LayoutModule {
        dir: root.join(crate::build::feature::tree_dir(&runtime.feature)),
        path: runtime.declared.ext_layout.clone(),
    }
}

#[cfg(test)]
#[path = "generate_tests.rs"]
mod tests;
