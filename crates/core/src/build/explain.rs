// SPDX-License-Identifier: Apache-2.0
//! `lunar explain`: where a feature, a Kconfig symbol or a module comes
//! from, and with `--profile` why a build of that profile has it.
//!
//! The definition view reads the vendor index (the locked commit or a
//! `--vendor-dir` working tree) and the project's layer files. The profile
//! view resolves the profile exactly as `lunar profile show --resolved`
//! does and reports the entries that concern the subject.

use std::collections::BTreeSet;
use std::fs;

use anyhow::Result;
use lunar_plugin_api::scan::NativeExports;
use serde::Serialize;

use crate::build::index::VendorIndex;
use crate::build::manifest::manifest::OriginKind;
use crate::build::manifest::{self, CheckOptions, KernelCheck, ParsedFeature, derive};
use crate::build::show::{self, ItemOrigin};
use crate::build::vendor::{self, VendorInput};
use crate::build::vendor_manifest::{Visibility, VisibilitySource};
use crate::config::{FeatureMode, Project};
use crate::infra::error::ConfigError;
use crate::infra::home::Home;

pub const EXPLAIN_SCHEMA_VERSION: u32 = 1;

pub use crate::build::manifest::derive::EXPORT_GOLDEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Feature,
    Symbol,
    Module,
}

impl Kind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "feature" => Some(Self::Feature),
            "symbol" => Some(Self::Symbol),
            "module" => Some(Self::Module),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feature => "feature",
            Self::Symbol => "symbol",
            Self::Module => "module",
        }
    }
}

/// A file and line that mention the subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mention {
    /// Relative to the vendor root for vendor files, to the project root
    /// for layer files.
    pub file: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorOf {
    pub id: String,
    pub namespace: String,
    /// The feature's effective visibility: its own, otherwise its vendor's.
    pub visibility: Option<Visibility>,
    /// Where `visibility` comes from; `None` with `visibility`.
    pub visibility_source: Option<VisibilitySource>,
}

/// `[origin]` of a feature. `vendor` here is the upstream author of the
/// code (for example `xiaomi`), not the lunar vendor the feature belongs to.
#[derive(Debug, Clone, Serialize)]
pub struct OriginOf {
    pub kind: Option<&'static str>,
    pub vendor: Option<String>,
    /// The implementations an original feature consulted; left out when
    /// it names none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reference: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RelationList {
    pub requires: Vec<String>,
    pub optional: Vec<String>,
    pub corequires: Vec<String>,
    pub after: Vec<String>,
    pub conflicts: Vec<String>,
    /// The stock modules of `[stock] replaces`, `true` resolved to the
    /// feature's objects (the JSON name predates the `[stock]` table).
    pub replaces_modules: Vec<String>,
}

/// A relation of another feature that names the subject.
#[derive(Debug, Clone, Serialize)]
pub struct ReverseRelation {
    pub feature: String,
    pub vendor: String,
    /// `requires`, `optional`, `corequires`, `after` or `conflicts`.
    pub relation: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct FeatureDefinition {
    pub id: String,
    pub vendor: VendorOf,
    /// The lunar.toml entry ID of the repository the feature comes from;
    /// none for lunar's repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub aliases: Vec<String>,
    pub origin: OriginOf,
    pub branches: Vec<String>,
    pub modes: Vec<String>,
    pub relations: RelationList,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<String>,
    pub required_by: Vec<ReverseRelation>,
    /// soc, oem, device and profile files that name the feature (by ID or
    /// alias).
    pub layers: Vec<Mention>,
    /// The plugin the feature names (`plugin` of its manifest), which
    /// alone selects it and sets its options.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<PluginOf>,
    /// The values of a v2 feature's definition that are derived, defaults
    /// or overrides, and its modules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived: Option<Derived>,
}

/// The plugin a feature names, and the vendor that declares it.
#[derive(Debug, Clone, Serialize)]
pub struct PluginOf {
    pub name: String,
    pub vendor: String,
}

/// The derived view of a v2 feature: its modules, and each value of its
/// definition that is derived or a default (left out of the files) or that
/// overrides one, with where it comes from.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Derived {
    pub modules: Vec<derive::Module>,
    pub fields: Vec<derive::Field>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolOwner {
    pub feature: String,
    pub vendor: String,
    pub option: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolDefinition {
    /// Without the `CONFIG_` prefix.
    pub symbol: String,
    /// The feature options that define it; empty for a kernel symbol.
    pub defined_by: Vec<SymbolOwner>,
    /// Lines of feature definition files (other than the defining option)
    /// and of layer files that mention it.
    pub mentions: Vec<Mention>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleObject {
    pub feature: String,
    pub vendor: String,
    pub object: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleDefinition {
    /// Without `.ko`.
    pub module: String,
    /// Feature objects that build `<module>.ko` in module mode.
    pub built_by: Vec<ModuleObject>,
    /// Features that replace the stock module (`[stock] replaces`); their
    /// relation is `replaces_modules`.
    pub replaced_by: Vec<ReverseRelation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Definition {
    Feature(Box<FeatureDefinition>),
    Symbol(SymbolDefinition),
    Module(ModuleDefinition),
}

/// How the subject appears in a build of the profile.
#[derive(Debug, Clone, Serialize)]
pub struct InProfile {
    pub profile: String,
    pub branch: String,
    /// Feature: selected. Symbol: written by a config fragment or defined
    /// by a selected feature. Module: built by or replaced by a selected
    /// feature.
    pub present: bool,
    /// The selected features involved, each with its mode and the layer
    /// that selected it.
    pub features: Vec<ProfileFeature>,
    /// Symbol: the config fragment lines that set it, in write order (the
    /// last one wins).
    pub config: Vec<ProfileLine>,
    /// Feature: the layer that excluded it.
    pub excluded_by: Option<ItemOrigin>,
    /// The vendor source the build reads.
    pub vendor_source: Option<vendor::VendorRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileFeature {
    pub id: String,
    pub vendor: String,
    /// The lunar.toml entry ID of the repository the feature comes from;
    /// none for lunar's repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub mode: FeatureMode,
    /// What the feature does with the subject: `selected`, `defines`,
    /// `builds` or `replaces`.
    pub role: &'static str,
    #[serde(flatten)]
    pub origin: ItemOrigin,
    /// Every reason the feature is in the plan; `origin` is the first's.
    pub selected_by: Vec<crate::build::show::Selection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileLine {
    pub fragment: String,
    pub line: String,
    #[serde(flatten)]
    pub origin: ItemOrigin,
}

/// The output of `lunar explain`.
#[derive(Debug, Clone, Serialize)]
pub struct Explanation {
    pub schema_version: u32,
    pub subject: String,
    pub kind: Kind,
    pub definition: Definition,
    pub in_profile: Option<InProfile>,
}

pub struct Request<'a> {
    pub subject: &'a str,
    pub kind: Option<Kind>,
    pub profile: Option<&'a str>,
    pub input: &'a VendorInput,
}

pub fn explain(project: &Project, home: &Home, request: &Request<'_>) -> Result<Explanation> {
    let index = vendor::derivation_index(project, home, request.input)?;
    let report = manifest::check(
        &index,
        Some(&[]),
        &CheckOptions {
            generate_modinfo: project.config.general.generate_modinfo,
            kernel: KernelCheck::Skip,
            repo_wide: false,
            today: crate::source::version::Date::today_utc(),
            review_after: None,
        },
    )?;
    let subject = request.subject.trim();
    let kind = match request.kind {
        Some(kind) => kind,
        None => classify(&index, &report.parsed, subject)?,
    };
    let definition = match kind {
        Kind::Feature => Definition::Feature(Box::new(feature_definition(
            project,
            &index,
            &report.parsed,
            subject,
        )?)),
        Kind::Symbol => Definition::Symbol(symbol_definition(
            project,
            &index,
            &report.parsed,
            symbol_name(subject),
        )),
        Kind::Module => Definition::Module(module_definition(
            &index,
            &report.parsed,
            module_name(subject),
        )),
    };
    let in_profile = match request.profile {
        Some(profile) => Some(in_profile(
            project,
            home,
            profile,
            request.input,
            &definition,
        )?),
        None => None,
    };
    Ok(Explanation {
        schema_version: EXPLAIN_SCHEMA_VERSION,
        subject: subject.to_string(),
        kind,
        definition,
        in_profile,
    })
}

fn symbol_name(subject: &str) -> &str {
    subject.strip_prefix("CONFIG_").unwrap_or(subject)
}

fn module_name(subject: &str) -> &str {
    subject.strip_suffix(".ko").unwrap_or(subject)
}

fn is_symbol_like(subject: &str) -> bool {
    !subject.is_empty()
        && subject
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && subject.starts_with(|c: char| c.is_ascii_uppercase())
}

fn module_objects<'a>(
    parsed: &'a std::collections::BTreeMap<String, ParsedFeature>,
    module: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    parsed.values().flat_map(move |p| {
        p.build
            .iter()
            .flat_map(|b| b.object.iter())
            .filter(move |o| o.get_ref().name == module)
            .map(move |o| (p.id.as_str(), o.get_ref().name.as_str()))
    })
}

fn replacing<'a>(
    parsed: &'a std::collections::BTreeMap<String, ParsedFeature>,
    module: &'a str,
) -> impl Iterator<Item = &'a str> + 'a {
    parsed.values().filter_map(move |p| {
        p.replaced_modules()
            .iter()
            .any(|m| m == module)
            .then_some(p.id.as_str())
    })
}

/// The kind of `subject`: a symbol when it starts with `CONFIG_` or is
/// upper case, a feature when it is an ID or alias, a module when it ends
/// in `.ko` or names a feature object or replaced module.
fn classify(
    index: &VendorIndex,
    parsed: &std::collections::BTreeMap<String, ParsedFeature>,
    subject: &str,
) -> Result<Kind> {
    let mut kinds = Vec::new();
    if subject.starts_with("CONFIG_") || is_symbol_like(subject) {
        kinds.push(Kind::Symbol);
    }
    if index.ids_of(subject).is_some() {
        kinds.push(Kind::Feature);
    }
    let module = module_name(subject);
    if subject.ends_with(".ko")
        || module_objects(parsed, module).next().is_some()
        || replacing(parsed, module).next().is_some()
    {
        kinds.push(Kind::Module);
    }
    match kinds.as_slice() {
        [kind] => Ok(*kind),
        [] => {
            let suggestion = index
                .resolve(&[subject.to_string()])
                .err()
                .and_then(|e| e.problems.into_iter().next())
                .unwrap_or_default();
            Err(ConfigError::new(format!(
                "{subject} is not a feature ID or alias, a Kconfig symbol or a module name{}",
                suggestion
                    .find("(did you mean")
                    .map(|at| format!(" {}", &suggestion[at..]))
                    .unwrap_or_default()
            ))
            .with_code("explain.unknown_subject")
            .with_hint("name a feature ID, a CONFIG_ symbol or a module name, or pass --kind")
            .with_next("lunar vendor list")
            .into())
        }
        several => Err(ConfigError::new(format!(
            "{subject} could be a {}; pass --kind",
            several
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(" or ")
        ))
        .with_code("explain.ambiguous")
        .with_hint("pass --kind feature, --kind symbol or --kind module")
        .with_next(format!(
            "lunar explain {subject} --kind {}",
            several[0].as_str()
        ))
        .into()),
    }
}

fn vendor_of(index: &VendorIndex, id: &str) -> VendorOf {
    let entry = index.vendor_entry_of(id);
    let effective = index.visibility_of(id);
    VendorOf {
        id: index.vendor_of(id).to_string(),
        namespace: entry
            .map(|v| v.manifest.namespace.clone())
            .unwrap_or_default(),
        visibility: effective.map(|(visibility, _)| visibility),
        visibility_source: effective.map(|(_, source)| source),
    }
}

fn feature_definition(
    project: &Project,
    index: &VendorIndex,
    parsed: &std::collections::BTreeMap<String, ParsedFeature>,
    subject: &str,
) -> Result<FeatureDefinition> {
    let ids = index.resolve(&[subject.to_string()])?.ids();
    if ids.len() != 1 {
        return Err(ConfigError::new(format!(
            "{subject} is an alias of several features ({}); explain one of them",
            ids.join(", ")
        ))
        .with_code("explain.ambiguous")
        .with_hint("name one feature ID")
        .with_next(format!("lunar explain {}", ids[0]))
        .into());
    }
    let id = &ids[0];
    let feature = &index.features[id];
    let manifest = parsed.get(id).and_then(|p| p.manifest.as_ref());
    let relations = manifest
        .map(|m| RelationList {
            requires: m.relations.requires.clone(),
            optional: m.relations.optional.clone(),
            corequires: m.relations.corequires.clone(),
            after: m.relations.after.clone(),
            conflicts: m.relations.conflicts.clone(),
            replaces_modules: parsed
                .get(id)
                .map(ParsedFeature::replaced_modules)
                .unwrap_or_default(),
        })
        .unwrap_or_default();
    let mut required_by = Vec::new();
    for other in parsed.values() {
        let Some(m) = &other.manifest else { continue };
        for (relation, list) in [
            ("requires", &m.relations.requires),
            ("optional", &m.relations.optional),
            ("corequires", &m.relations.corequires),
            ("after", &m.relations.after),
            ("conflicts", &m.relations.conflicts),
        ] {
            if list.contains(id) {
                required_by.push(ReverseRelation {
                    feature: other.id.clone(),
                    vendor: index.vendor_of(&other.id).to_string(),
                    relation,
                });
            }
        }
    }
    let mut names: Vec<&str> = vec![id.as_str()];
    names.extend(feature.aliases.iter().map(String::as_str));
    let layers = layer_mentions(project, &|line| {
        names.iter().any(|n| line.contains(&format!("\"{n}\"")))
    });
    let derived = Some(derived_view(index, feature)?);
    Ok(FeatureDefinition {
        id: id.clone(),
        vendor: vendor_of(index, id),
        repository: index.other_repository_of(id).map(str::to_string),
        aliases: feature.aliases.clone(),
        origin: OriginOf {
            kind: manifest.map(|m| origin_kind(m.origin.kind)),
            vendor: manifest.and_then(|m| m.origin.vendor.clone()),
            reference: manifest
                .map(|m| m.origin.reference.clone())
                .unwrap_or_default(),
        },
        branches: manifest
            .map(|m| m.support.branches.clone())
            .unwrap_or_default(),
        modes: manifest
            .map(|m| {
                m.support
                    .modes
                    .iter()
                    .map(|m| m.as_str().to_string())
                    .collect()
            })
            .unwrap_or_default(),
        relations,
        off: if crate::build::levels::hidden(crate::build::problem::codes::N_OFF) {
            Vec::new()
        } else {
            super::off::notes(index, parsed, Some(std::slice::from_ref(id)))
                .into_iter()
                .map(|note| note.message)
                .collect()
        },
        required_by,
        layers,
        plugin: index.plugin_of(id).map(|name| PluginOf {
            name: name.to_string(),
            vendor: index.vendor_of(id).to_string(),
        }),
        derived,
    })
}

/// The derived view of v2 feature `feature` (see [`Derived`]): its
/// definition parsed with every derived value, the parameters included, and
/// its modules with the exports of its golden, which the sources of each
/// module attribute when it has several.
fn derived_view(
    index: &VendorIndex,
    feature: &crate::build::index::IndexedFeature,
) -> Result<Derived> {
    let parsed = manifest::parse_indexed(index, feature)?;
    let Some(build) = &parsed.build else {
        return Ok(Derived {
            modules: Vec::new(),
            fields: parsed.derived,
        });
    };
    let several = build.object.len() > 1;
    let mut wanted = vec![feature.file(derive::EXPORT_GOLDEN)];
    if several {
        wanted.extend(
            feature
                .paths
                .iter()
                .filter(|p| !p.starts_with("patches/"))
                .filter(|p| p.ends_with(".rs") || p.ends_with(".c") || p.ends_with(".h"))
                .map(|p| feature.file(p)),
        );
    }
    let files = if feature.paths.iter().any(|p| p == derive::EXPORT_GOLDEN) || several {
        index.read_files_if_present(&wanted)?
    } else {
        Default::default()
    };
    let text = |path: &str| {
        files
            .get(&feature.file(path))
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    // Only a feature with several modules reads its sources for their exports.
    let none = NativeExports::default();
    let exports = match several {
        true => feature.facts()?.native_exports()?,
        false => &none,
    };
    let golden = text(derive::EXPORT_GOLDEN)
        .map(|t| derive::golden_exports(&t))
        .unwrap_or_default();
    let modules = derive::modules(
        &feature.paths,
        build,
        parsed.manifest.as_ref(),
        &golden,
        |path| {
            text(path)
                .map(|t| manifest::deps::source_exports(path, &t, exports))
                .unwrap_or_default()
        },
    );
    Ok(Derived {
        modules,
        fields: parsed.derived,
    })
}

fn origin_kind(kind: OriginKind) -> &'static str {
    match kind {
        OriginKind::Original => "original",
        OriginKind::Backport => "backport",
        OriginKind::Reverse => "reverse",
        OriginKind::Import => "import",
    }
}

/// Lines of the board files (soc, oem, OEM OS version, device, stock) and
/// the profile files for which `wanted` holds.
fn layer_mentions(project: &Project, wanted: &dyn Fn(&str) -> bool) -> Vec<Mention> {
    let mut files = project.devices.files();
    // Every profile file, those in subdirectories of `profiles/` included,
    // in name order.
    files.extend(project.profiles.values().map(crate::config::Profile::file));
    let mut out = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(project.root.join(&file)) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if wanted(line) {
                out.push(Mention {
                    file: file.clone(),
                    line: i + 1,
                    text: line.trim().to_string(),
                });
            }
        }
    }
    out
}

/// Whether `line` holds `word` delimited by non-identifier characters.
fn has_word(line: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    line.match_indices(word).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

fn symbol_definition(
    project: &Project,
    index: &VendorIndex,
    parsed: &std::collections::BTreeMap<String, ParsedFeature>,
    symbol: &str,
) -> SymbolDefinition {
    let mut defined_by = Vec::new();
    for p in parsed.values() {
        for option in p.options.iter().flat_map(|o| &o.list) {
            if option.symbols().any(|s| s == symbol) {
                defined_by.push(SymbolOwner {
                    feature: p.id.clone(),
                    vendor: index.vendor_of(&p.id).to_string(),
                    option: option.key.clone(),
                });
            }
        }
    }
    let mut mentions = Vec::new();
    for feature in index.features.values() {
        for (file, text) in &feature.texts {
            for (i, line) in text.lines().enumerate() {
                if has_word(line, symbol) || has_word(line, &format!("CONFIG_{symbol}")) {
                    mentions.push(Mention {
                        file: feature.file(file),
                        line: i + 1,
                        text: line.trim().to_string(),
                    });
                }
            }
        }
    }
    mentions.extend(layer_mentions(project, &|line| has_word(line, symbol)));
    SymbolDefinition {
        symbol: symbol.to_string(),
        defined_by,
        mentions,
    }
}

fn module_definition(
    index: &VendorIndex,
    parsed: &std::collections::BTreeMap<String, ParsedFeature>,
    module: &str,
) -> ModuleDefinition {
    ModuleDefinition {
        module: module.to_string(),
        built_by: module_objects(parsed, module)
            .map(|(feature, object)| ModuleObject {
                feature: feature.to_string(),
                vendor: index.vendor_of(feature).to_string(),
                object: object.to_string(),
            })
            .collect(),
        replaced_by: replacing(parsed, module)
            .map(|feature| ReverseRelation {
                feature: feature.to_string(),
                vendor: index.vendor_of(feature).to_string(),
                relation: "replaces_modules",
            })
            .collect(),
    }
}

fn in_profile(
    project: &Project,
    home: &Home,
    profile: &str,
    input: &VendorInput,
    definition: &Definition,
) -> Result<InProfile> {
    let mut excluded = Vec::new();
    let mut branch = String::new();
    let resolved = show::resolve_with(project, home, profile, input, &mut |inspect| {
        branch = inspect.source.kmi.branch.clone();
        if let Some(device) = inspect.device {
            excluded = device.excluded.clone();
        }
        Ok(())
    })?;
    let selected = |id: &str, role: &'static str| {
        resolved
            .features
            .iter()
            .find(|f| f.id == id)
            .map(|f| ProfileFeature {
                id: f.id.clone(),
                vendor: f.vendor.clone(),
                repository: f.repository.clone(),
                mode: f.mode,
                role,
                origin: f.origin.clone(),
                selected_by: f.selected_by.clone(),
            })
    };
    let mut result = InProfile {
        profile: resolved.profile.clone(),
        branch,
        present: false,
        features: Vec::new(),
        config: Vec::new(),
        excluded_by: None,
        vendor_source: resolved.vendor.clone(),
    };
    match definition {
        Definition::Feature(feature) => {
            result.features.extend(selected(&feature.id, "selected"));
            result.present = !result.features.is_empty();
            result.excluded_by =
                excluded
                    .iter()
                    .find(|e| e.name == feature.id)
                    .map(|e| ItemOrigin {
                        layer: e.excluded_by.layer.as_str().to_string(),
                        file: e.excluded_by.file.clone(),
                        line: None,
                    });
        }
        Definition::Symbol(symbol) => {
            let set = format!("CONFIG_{}=", symbol.symbol);
            let unset = format!("# CONFIG_{} is not set", symbol.symbol);
            result.config = resolved
                .config
                .iter()
                .filter(|l| l.line.starts_with(&set) || l.line.trim() == unset)
                .map(|l| ProfileLine {
                    fragment: l.fragment.clone(),
                    line: l.line.clone(),
                    origin: l.origin.clone(),
                })
                .collect();
            let owners: BTreeSet<&str> = symbol
                .defined_by
                .iter()
                .map(|o| o.feature.as_str())
                .collect();
            result
                .features
                .extend(owners.into_iter().filter_map(|id| selected(id, "defines")));
            result.present = !result.config.is_empty() || !result.features.is_empty();
        }
        Definition::Module(module) => {
            for object in &module.built_by {
                if let Some(f) = selected(&object.feature, "builds")
                    && f.mode == FeatureMode::Module
                {
                    result.features.push(f);
                }
            }
            for replacer in &module.replaced_by {
                result
                    .features
                    .extend(selected(&replacer.feature, "replaces"));
            }
            result.present = !result.features.is_empty();
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_symbols() {
        assert!(has_word("depends = \"LUNAR_X && Y\"", "LUNAR_X"));
        assert!(!has_word("LUNAR_XY", "LUNAR_X"));
        assert!(has_word("CONFIG_LUNAR_X=y", "CONFIG_LUNAR_X"));
        assert!(is_symbol_like("LUNAR_WALT"));
        assert!(!is_symbol_like("sched/walt"));
        assert_eq!(symbol_name("CONFIG_A"), "A");
        assert_eq!(module_name("zram.ko"), "zram");
    }
}
