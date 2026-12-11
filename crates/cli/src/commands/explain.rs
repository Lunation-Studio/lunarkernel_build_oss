// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use serde::Serialize;

use crate::Cli;
use crate::commands::common::{Context, repository_label, set_levels, start_dir};
use crate::output::{
    Output, Paint, Table, Tone, count, fields, fold, fold_key, folded_line, quote,
};
use lunar_core::ConfigError;
use lunar_core::build::check_all::{self, CheckAll, CheckProblem, Section, SectionResult, Status};
use lunar_core::build::explain::{self, Definition, Derived, Explanation, Kind};
use lunar_core::build::levels;
use lunar_core::build::manifest::derive::{Field, Origin};
use lunar_core::build::problem::{self, Class, Level};
use lunar_core::build::vendor::{self, VendorInput};
use lunar_core::build::vendor_manifest::VisibilitySource;
use lunar_core::config::Project;
use lunar_core::infra::report::{EXIT_CONFIG, EXIT_OK, display_lines};
use lunar_core::source::version::Date;

/// `lunar explain`.
pub(crate) fn cmd_explain(
    ctx: &Context,
    out: &Output,
    subject: &str,
    kind: Option<&str>,
    profile: Option<&str>,
    input: &VendorInput,
) -> Result<u8> {
    if let Some(profile) = profile {
        ctx.project.profile(profile)?;
    }
    ctx.home.ensure()?;
    let explanation = explain::explain(
        &ctx.project,
        &ctx.home,
        &explain::Request {
            subject,
            kind: kind.and_then(Kind::parse),
            profile,
            input,
        },
    )?;
    out.emit(&explanation, || explain_text(&explanation))?;
    Ok(EXIT_OK)
}

/// `lunar explain <code> --kind code`: the class of a finding's code, its
/// level by default and in this run (the project's `[lints]` count when the
/// command runs in a project), and what can change it.
pub(crate) fn cmd_explain_code(cli: &Cli, out: &Output, code: &str) -> Result<u8> {
    if let Ok(project) = Project::discover(&start_dir(cli)).and_then(|root| Project::load(&root)) {
        set_levels(cli, Some(&project.config.lints))?;
    }
    let info = problem::code_info(code).ok_or_else(|| {
        anyhow::Error::from(
            ConfigError::new(format!(
                "{code} is not the code of a finding; the codes and their classes are in docs/en/spec/errors.md"
            ))
            .with_code("explain.unknown_subject")
            .with_hint("a code is written as in a finding, such as W-DEP or tool.missing; a command error (a dotted code that stops the command) has no level")
            .with_next("lunar explain <code> --kind code"),
        )
    })?;
    let verdict = levels::verdict(code);
    let explanation = CodeExplanation {
        schema_version: 1,
        code: info.code,
        class: info.class,
        summary: info.summary,
        default_level: info.class.default_level(),
        level: verdict.level,
        downgraded: verdict.downgraded,
        strict: levels::current().strict(),
        adjust: adjust_text(info.class),
    };
    out.emit(&explanation, || {
        let level = match (explanation.level, explanation.downgraded) {
            (None, _) => "hidden".to_string(),
            (Some(level), Some(source)) => format!("{level} (lowered by {})", source.describe()),
            (Some(level), None) => level.to_string(),
        };
        let mut text = format!("{}  {}\n", explanation.code, explanation.summary);
        text.push_str(&fields(
            2,
            &[
                ("class", explanation.class.to_string()),
                ("default level", explanation.default_level.to_string()),
                ("level now", level),
                ("adjust", explanation.adjust.to_string()),
                ("more", "docs/en/spec/errors.md".to_string()),
            ],
        ));
        text
    })?;
    Ok(EXIT_OK)
}

/// What can change the level of a code of `class`.
fn adjust_text(class: Class) -> &'static str {
    match class {
        Class::Error => "nothing: an error is always reported as one; fix what it names",
        Class::Lint => {
            "fix what it names, or lower it with --warn <code>, LUNAR_WARN or lunar.toml [lints] (\"warn\"), or hide it with --allow or \"allow\"; --strict and CI keep it an error"
        }
        Class::Warning => {
            "it is always reported; lunar.toml [lints] can raise it to an error (\"deny\")"
        }
        Class::Note => {
            "--allow <code>, LUNAR_ALLOW or lunar.toml [lints] (\"allow\") hides it; [lints] can raise it (\"warn\" or \"deny\")"
        }
    }
}

#[derive(Serialize)]
struct CodeExplanation {
    schema_version: u32,
    code: &'static str,
    class: Class,
    summary: &'static str,
    default_level: Level,
    /// `None`: hidden in this run.
    level: Option<Level>,
    /// The source that lowered the lint.
    downgraded: Option<levels::Source>,
    strict: bool,
    adjust: &'static str,
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

/// One derived, default or overriding value as `<key> <value> ← <from>`,
/// an override with the value it replaces.
fn field_value(field: &Field) -> String {
    let from = match (field.origin, &field.derived) {
        (Origin::Override, Some(derived)) => {
            format!("override (derived {derived}; {})", field.from)
        }
        (Origin::Override, None) => format!("override ({})", field.from),
        (Origin::Default, _) => format!("{} (default)", field.from),
        (Origin::Derived, _) => field.from.to_string(),
    };
    let value = &field.value;
    if value.contains(['\n', '\r']) {
        format!("{value:?} \u{2190} {from}")
    } else {
        format!("{value} \u{2190} {from}")
    }
}

/// A parameter of a module as `param <name> <type> <perm> ← <from>`; a
/// written value that overrides the derived one is marked after it.
fn param_values(entries: &[&Field]) -> [String; 3] {
    let shown = |suffix: &str| {
        entries
            .iter()
            .find(|field| field.key.ends_with(suffix))
            .map(|field| match (field.origin, &field.derived) {
                (Origin::Override, Some(derived)) => {
                    format!("{} (override, derived {derived})", field.value)
                }
                _ => field.value.clone(),
            })
            .unwrap_or_default()
    };
    let from = entries
        .iter()
        .find(|f| f.origin != Origin::Override)
        .or(entries.first())
        .map(|f| format!("\u{2190} {}", f.from))
        .unwrap_or_default();
    if entries.is_empty() {
        [
            "not derived, written in manifest.toml".to_string(),
            String::new(),
            from,
        ]
    } else {
        [shown(".type"), shown(".perm"), from]
    }
}

/// The derived section of a feature: the values of the definition by
/// module, each with where it comes from. The derived object list shows as
/// the modules; a written one that overrides it shows as a value.
fn derived_text(derived: &Derived, text: &mut String) {
    let in_module = |key: &str| {
        derived.modules.iter().any(|m| {
            m.params
                .iter()
                .filter_map(|param| key.strip_prefix(&format!("params.{param}.")))
                .any(|key| matches!(key, "object" | "type" | "perm"))
        })
    };
    text.push_str("  derived\n");
    let rows: Vec<_> = derived
        .fields
        .iter()
        .filter(|field| {
            (field.key != "object" || field.origin == Origin::Override) && !in_module(&field.key)
        })
        .map(|field| (field.key.clone(), field_value(field)))
        .collect();
    text.push_str(&fields(4, &rows));
    for module in &derived.modules {
        let place = if module.dir.is_empty() {
            "feature root".to_string()
        } else {
            format!("{}/", module.dir)
        };
        text.push_str(&format!(
            "  module {} \u{2190} {place}, entry {}\n",
            module.name, module.entry
        ));
        let mut rows = Vec::new();
        if !module.exports.is_empty() {
            let gpl = module.exports.iter().filter(|e| e.gpl).count();
            rows.push((
                "exports",
                format!(
                    "{} (GPL {gpl}) \u{2190} {}",
                    module.exports.len(),
                    explain::EXPORT_GOLDEN
                ),
            ));
        }
        if !module.glue.is_empty() {
            let glue: Vec<String> = module
                .glue
                .iter()
                .map(|(kind, count)| format!("{kind} {count}"))
                .collect();
            rows.push((
                "glue",
                format!(
                    "{} \u{2190} Rust sources and headers of the feature",
                    glue.join(", ")
                ),
            ));
        }
        text.push_str(&fields(4, &rows));
        if !module.params.is_empty() {
            text.push_str("    params\n");
            let mut table = Table::new(&["NAME", "TYPE", "PERMISSION", "FROM"]);
            for param in &module.params {
                let prefix = format!("params.{param}.");
                let entries: Vec<&Field> = derived
                    .fields
                    .iter()
                    .filter(|f| f.key.starts_with(&prefix) && !f.key.ends_with(".object"))
                    .collect();
                let [kind, permission, from] = param_values(&entries);
                table.row([param.clone(), kind, permission, from]);
            }
            text.push_str(&table.render_indented(6));
        }
    }
}

/// The layer that selects a feature, from its first reason: `plugin
/// <name>` for a plan hook, `key <key> (plugin <name>)` for a key.
fn layer(feature: &explain::ProfileFeature) -> String {
    use lunar_core::build::show::Selection;
    match feature.selected_by.first() {
        Some(Selection::Plugin { plugin, .. }) => format!("plugin {plugin}"),
        Some(Selection::Key { key, plugin, .. }) => format!("key {key} (plugin {plugin})"),
        _ => feature.origin.layer.clone(),
    }
}

fn explain_text(e: &Explanation) -> String {
    let mut text = String::new();
    match &e.definition {
        Definition::Feature(f) => {
            text.push_str(&format!("feature {}\n", f.id));
            let mut rows = vec![("vendor", f.vendor.id.clone())];
            if let Some(repository) = &f.repository {
                rows.push(("repository", repository.clone()));
            }
            if let Some(visibility) = f.vendor.visibility {
                let source = match f.vendor.visibility_source {
                    Some(VisibilitySource::Feature) => " (set by the feature)",
                    Some(VisibilitySource::Vendor) => " (from the vendor)",
                    None => "",
                };
                rows.push(("visibility", format!("{}{source}", visibility.as_str())));
            }
            if let Some(kind) = f.origin.kind {
                rows.push((
                    "origin",
                    format!(
                        "{kind}{}",
                        f.origin
                            .vendor
                            .as_ref()
                            .map(|v| format!(" from {v}"))
                            .unwrap_or_default()
                    ),
                ));
            }
            for r in &f.origin.reference {
                rows.push(("reference", r.clone()));
            }
            rows.push(("branches", list(&f.branches)));
            rows.push(("modes", list(&f.modes)));
            if !f.aliases.is_empty() {
                rows.push(("aliases", list(&f.aliases)));
            }
            for (name, items) in [
                ("requires", &f.relations.requires),
                ("optional", &f.relations.optional),
                ("corequires", &f.relations.corequires),
                ("after", &f.relations.after),
                ("conflicts", &f.relations.conflicts),
                ("replaces", &f.relations.replaces_modules),
            ] {
                if !items.is_empty() {
                    rows.push((name, list(items)));
                }
            }
            for note in &f.off {
                rows.push(("off", note.clone()));
            }
            if let Some(plugin) = &f.plugin {
                rows.push((
                    "plugin",
                    format!("{} (vendor {})", plugin.name, plugin.vendor),
                ));
            }
            text.push_str(&fields(2, &rows));
            if !f.required_by.is_empty() {
                text.push_str("  named by\n");
                let mut table = Table::new(&["FEATURE", "RELATION", "VENDOR"]);
                for r in &f.required_by {
                    table.row([r.feature.clone(), r.relation.to_string(), r.vendor.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
            if !f.layers.is_empty() {
                text.push_str("  layers\n");
                let mut table = Table::new(&["FILE", "TEXT"]);
                for m in &f.layers {
                    table.row([format!("{}:{}", m.file, m.line), m.text.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
            if let Some(derived) = &f.derived {
                derived_text(derived, &mut text);
            }
        }
        Definition::Symbol(s) => {
            text.push_str(&format!("symbol CONFIG_{}\n", s.symbol));
            if s.defined_by.is_empty() {
                text.push_str("  defined by no feature (a kernel symbol, or unknown)\n");
            }
            if !s.defined_by.is_empty() {
                text.push_str("  defined by\n");
                let mut table = Table::new(&["FEATURE", "OPTION", "VENDOR"]);
                for o in &s.defined_by {
                    table.row([o.feature.clone(), o.option.clone(), o.vendor.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
            if !s.mentions.is_empty() {
                text.push_str("  mentions\n");
                let mut table = Table::new(&["FILE", "TEXT"]);
                for m in &s.mentions {
                    table.row([format!("{}:{}", m.file, m.line), m.text.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
        }
        Definition::Module(m) => {
            text.push_str(&format!("module {}.ko\n", m.module));
            if !m.built_by.is_empty() {
                text.push_str("  built by\n");
                let mut table = Table::new(&["FEATURE", "OBJECT", "VENDOR"]);
                for o in &m.built_by {
                    table.row([o.feature.clone(), o.object.clone(), o.vendor.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
            if !m.replaced_by.is_empty() {
                text.push_str("  replaced by\n");
                let mut table = Table::new(&["FEATURE", "VENDOR"]);
                for r in &m.replaced_by {
                    table.row([r.feature.clone(), r.vendor.clone()]);
                }
                text.push_str(&table.render_indented(4));
            }
            if m.built_by.is_empty() && m.replaced_by.is_empty() {
                text.push_str("  no feature builds or replaces it\n");
            }
        }
    }
    if let Some(p) = &e.in_profile {
        text.push_str(&format!(
            "\nin profile {} (branch {}): {}\n",
            p.profile,
            p.branch,
            if p.present { "present" } else { "absent" }
        ));
        if !p.features.is_empty() {
            text.push_str("  features\n");
            let repositories = p.features.iter().any(|f| f.repository.is_some());
            let mut headers = vec!["ROLE", "ID", "MODE", "VENDOR"];
            if repositories {
                headers.push("REPOSITORY");
            }
            headers.extend(["LAYER", "FILE"]);
            let mut table = Table::new(&headers);
            for f in &p.features {
                let mut row = vec![
                    f.role.to_string(),
                    f.id.clone(),
                    f.mode.as_str().to_string(),
                    f.vendor.clone(),
                ];
                if repositories {
                    row.push(repository_label(f.repository.as_deref()));
                }
                row.extend([layer(f), f.origin.file.clone()]);
                table.row(row);
            }
            text.push_str(&table.render_indented(4));
        }
        if !p.config.is_empty() {
            text.push_str("  config\n");
            let mut table = Table::new(&["FRAGMENT", "LAYER", "FILE", "LINE"]);
            for l in &p.config {
                table.row([
                    l.fragment.clone(),
                    l.origin.layer.clone(),
                    l.origin.file.clone(),
                    l.line.clone(),
                ]);
            }
            text.push_str(&table.render_indented(4));
        }
        if let Some(by) = &p.excluded_by {
            text.push_str(&fields(
                2,
                &[("excluded by", format!("{} {}", by.layer, by.file))],
            ));
        }
    }
    text
}

/// `lunar check --all`.
pub(crate) fn cmd_check_all(
    ctx: &Context,
    out: &Output,
    input: &vendor::VendorInput,
    strict: bool,
    offline: bool,
    only: &[String],
) -> Result<u8> {
    ctx.home.ensure()?;
    let only: Vec<Section> = only.iter().filter_map(|s| Section::parse(s)).collect();
    let result = check_all::run(
        &ctx.project,
        &ctx.home,
        &check_all::Request {
            lock: &ctx.lock,
            vendor: input,
            strict,
            offline,
            only: &only,
            today: Date::today_utc(),
        },
    )?;
    // The trees the files of the problems are relative to, for the quoted
    // source lines: the one the vendor and allow sections read, and the
    // project.
    let roots = Roots {
        vendor: vendor::tree_to_read(&ctx.project, input.lunar()).ok(),
        repositories: result
            .sections
            .iter()
            .filter_map(|s| s.repository.as_deref())
            .filter_map(|id| {
                let selected =
                    vendor::select(&ctx.project, &ctx.home, input, id, input.tree(id)).ok()?;
                Some((id.to_string(), selected.root))
            })
            .collect(),
        project: &ctx.project.root,
    };
    out.emit(&result, || {
        check_text(&result, out.paint(), out.is_verbose(), &roots)
    })?;
    Ok(if result.status == Status::Fail {
        EXIT_CONFIG
    } else {
        EXIT_OK
    })
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Pass => "pass",
        Status::Fail => "fail",
        Status::Skipped => "skipped",
        Status::Unavailable => "unavailable",
    }
}

/// The trees that the files of `lunar check --all` are relative to.
struct Roots<'a> {
    /// The vendor tree of the `vendor` and `allow` sections, when it exists.
    vendor: Option<PathBuf>,
    /// The tree of each repository of a `vendor` item with a `repository`.
    repositories: BTreeMap<String, PathBuf>,
    project: &'a Path,
}

impl Roots<'_> {
    /// The tree that the file of problem `p` of section `section` is
    /// relative to. The `format` section names a script of the project or
    /// of the vendor tree, without a line, and quotes nothing.
    fn of(&self, section: &SectionResult, p: &CheckProblem) -> Option<&Path> {
        if let Some(id) = &section.repository {
            return self.repositories.get(id).map(PathBuf::as_path);
        }
        match section.name {
            Section::Vendor => self.vendor.as_deref(),
            Section::Allow if p.vendor.is_some() => self.vendor.as_deref(),
            Section::Allow
            | Section::Lock
            | Section::Profiles
            | Section::Devices
            | Section::Pins
            | Section::Index => Some(self.project),
            Section::Format | Section::Repositories => None,
        }
    }
}

/// The text of `lunar check --all`. Codes, places, messages and the
/// entries' reasons come from files and tools: escaped for the terminal.
/// Findings that one cause reports at many places print once with a count,
/// and the permanent exemptions as one count line, unless `verbose`.
fn check_text(result: &CheckAll, paint: Paint, verbose: bool, roots: &Roots) -> String {
    let mut text = String::new();
    for section in &result.sections {
        let keys: Vec<String> = section
            .problems
            .iter()
            .map(|p| fold_key(&p.code, p.level.as_str(), &p.message))
            .collect();
        for (index, more) in fold(&keys, verbose) {
            let p = &section.problems[index];
            let place = match (&p.file, p.line) {
                (Some(file), Some(line)) => format!("{file}:{line}"),
                (Some(file), None) => file.clone(),
                _ => p.subject.clone().unwrap_or_default(),
            };
            let words = [
                section.label(),
                display_lines(&p.code),
                paint.level(p.level),
                display_lines(&place),
                display_lines(&p.message),
            ];
            let words: Vec<&str> = words
                .iter()
                .map(String::as_str)
                .filter(|w| !w.is_empty())
                .collect();
            text.push_str(&words.join(" "));
            text.push('\n');
            if let (Some(file), Some(line), Some(root)) = (&p.file, p.line, roots.of(section, p)) {
                text.push_str(&quote(root, file, line, p.column));
            }
            if more > 0 {
                text.push_str(&folded_line(more));
            }
        }
    }
    if let Some(summary) = &result.allow {
        text.push_str(&permanent_text(&summary.permanent, verbose));
    }
    text.push_str(&section_lines(result, paint));
    let downgraded = result
        .sections
        .iter()
        .flat_map(|s| &s.problems)
        .filter(|p| p.downgraded)
        .map(|p| p.code.as_str());
    for line in levels::summary_lines(downgraded, &result.suppressed) {
        text.push_str(&format!("{line}\n"));
    }
    text.push_str(&format!(
        "check --all{}: {}\n",
        if result.strict { " --strict" } else { "" },
        status_word(paint, result.status)
    ));
    text
}

/// How many checks the line of permanent entries names.
const PERMANENT_CHECKS: usize = 3;

/// The permanent exemption entries: one line each with `verbose`, else one
/// line that counts them by check.
fn permanent_text(entries: &[lunar_core::allow::Entry], verbose: bool) -> String {
    if entries.is_empty() {
        return String::new();
    }
    if !verbose {
        let mut by_check: BTreeMap<&str, usize> = BTreeMap::new();
        for entry in entries {
            *by_check.entry(entry.check.as_str()).or_default() += 1;
        }
        let mut by_check: Vec<(&str, usize)> = by_check.into_iter().collect();
        by_check.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        // The checks with the most entries; the rest are in the list.
        let mut counts: Vec<String> = by_check
            .iter()
            .take(PERMANENT_CHECKS)
            .map(|(check, n)| format!("{} {n}", display_lines(check)))
            .collect();
        if by_check.len() > PERMANENT_CHECKS {
            counts.push("…".to_string());
        }
        return format!(
            "allow permanent: {} in {} ({}); lunar allow list --permanent lists them\n",
            match entries.len() {
                1 => "1 entry".to_string(),
                n => format!("{n} entries"),
            },
            count(by_check.len(), "check"),
            counts.join(", ")
        );
    }
    let mut text = String::new();
    for entry in entries {
        text.push_str(&format!(
            "allow permanent {} {}:{} reviewed {}: {}\n",
            display_lines(&entry.label()),
            display_lines(&entry.file),
            entry.line.unwrap_or(0),
            entry.reviewed.map(|d| d.to_string()).unwrap_or_default(),
            display_lines(entry.permanent_reason.as_deref().unwrap_or_default())
        ));
    }
    text
}

/// One line per section: its name, its status (colored), its counts, the
/// input it read and why it did not pass, aligned by the widest name and
/// status.
fn section_lines(result: &CheckAll, paint: Paint) -> String {
    let name_width = result
        .sections
        .iter()
        .map(|s| s.label().len())
        .max()
        .unwrap_or(0);
    let status_width = result
        .sections
        .iter()
        .map(|s| status_name(s.status).len())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    for section in &result.sections {
        let status = status_name(section.status);
        text.push_str(&format!(
            "{:<name_width$}  {}{}  {}, {} ({}){}\n",
            section.label(),
            status_word(paint, section.status),
            " ".repeat(status_width - status.len()),
            count(section.errors, "error"),
            count(section.warnings, "warning"),
            section.input,
            section
                .reason
                .as_ref()
                .map(|r| format!(": {}", display_lines(r)))
                .unwrap_or_default()
        ));
    }
    text
}

/// The status word in its color: pass green, fail red, the others yellow.
fn status_word(paint: Paint, status: Status) -> String {
    let tone = match status {
        Status::Pass => Tone::Help,
        Status::Fail => Tone::Error,
        Status::Skipped | Status::Unavailable => Tone::Warning,
    };
    paint.tone(tone, status_name(status))
}
