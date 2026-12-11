// SPDX-License-Identifier: Apache-2.0
//! `lunar check --all`: one entry point for the checks that need no kernel
//! build. Each section runs on its own; a failing section does not stop the
//! others, and the result lists every section with its problems.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use serde::Serialize;

use crate::allow;
use crate::build::index::VendorIndex;
use crate::build::levels;
use crate::build::pins;
use crate::build::problem::{self, Class, Level, Problem, codes};
use crate::build::profile_lint;
use crate::build::show;
use crate::build::vendor::{self, VendorInput};
use crate::config::Project;
use crate::config::device::{device_file, per_stock};
use crate::config::lock::{LOCK_FILE, Lock};
use crate::device::boot;
use crate::infra::devtools;
use crate::infra::error::{ConfigError, error_report, explicit_code};
use crate::infra::home::Home;
use crate::infra::report::display_text;
use crate::kmi::scan::{self as source_scan, Scanned};
use crate::kmi::unsafe_source;
use crate::source::version::Date;

pub const CHECK_SCHEMA_VERSION: u32 = 1;
/// The environment variable that names the running lunar for the vendor's
/// format check, which runs its `lunar fmt` (as cargo names itself in
/// `CARGO` for the programs it starts).
pub const LUNAR_ENV: &str = "LUNAR";

/// The sections in the order they run; the names are part of the command
/// line interface (`--only`, `docs/en/spec/commands.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    Vendor,
    /// The working trees of every repository with features composed, in
    /// a project with several; it runs with `vendor` and has no `--only`
    /// name of its own.
    Repositories,
    Lock,
    Profiles,
    Devices,
    Format,
    Allow,
    Pins,
    Index,
}

impl Section {
    pub const ALL: [Section; 8] = [
        Section::Vendor,
        Section::Lock,
        Section::Profiles,
        Section::Devices,
        Section::Format,
        Section::Allow,
        Section::Pins,
        Section::Index,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Section::Vendor => "vendor",
            Section::Repositories => "repositories",
            Section::Lock => "lock",
            Section::Profiles => "profiles",
            Section::Devices => "devices",
            Section::Format => "format",
            Section::Allow => "allow",
            Section::Pins => "pins",
            Section::Index => "index",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    Skipped,
    Unavailable,
}

/// One problem of any section.
#[derive(Debug, Clone, Serialize)]
pub struct CheckProblem {
    pub code: String,
    /// The level after the adjustments.
    pub level: Level,
    /// The class of `code`; a code outside the table is a warning, and a
    /// command error that a section reports is an error.
    pub class: Class,
    /// A lint lowered to a warning by `--warn`, `LUNAR_WARN` or `[lints]`.
    pub downgraded: bool,
    pub vendor: Option<String>,
    /// The feature, profile or `<device>/<branch>` the problem belongs to.
    pub subject: Option<String>,
    pub file: Option<String>,
    pub line: Option<usize>,
    /// The 1-based column in `line`, when known (for the source line that
    /// the terminal output quotes).
    #[serde(skip)]
    pub column: Option<usize>,
    pub message: String,
    pub hint: Option<String>,
    pub next: Vec<String>,
}

impl CheckProblem {
    /// A problem with code `code`, at the level its class and the
    /// adjustments give it.
    pub fn new(code: impl Into<String>, message: String) -> Self {
        let code = code.into();
        let verdict = levels::verdict(&code);
        Self {
            code,
            level: verdict.level.unwrap_or(Level::Note),
            class: verdict.class,
            downgraded: verdict.downgraded.is_some(),
            vendor: None,
            subject: None,
            file: None,
            line: None,
            column: None,
            message,
            hint: None,
            next: Vec::new(),
        }
    }

    fn of(problem: Problem) -> Self {
        Self {
            code: problem.code.to_string(),
            level: problem.level,
            class: problem.class,
            downgraded: problem.downgraded,
            vendor: None,
            subject: None,
            file: Some(problem.file),
            line: problem.line,
            column: problem.column,
            message: problem.message,
            hint: None,
            next: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SectionResult {
    pub name: Section,
    /// The repository with features of a `vendor` item, in a project with
    /// several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub status: Status,
    /// What the section read: `workdir` (the local vendor clone's working
    /// tree), `locked` (the commits in lunar.lock), `vendor-dir` (the
    /// `--vendor-dir` tree) or `project` (the build project only).
    pub input: &'static str,
    /// Why the section was skipped or could not run.
    pub reason: Option<String>,
    pub errors: usize,
    pub warnings: usize,
    pub problems: Vec<CheckProblem>,
    /// The problems that `--allow`, `LUNAR_ALLOW` or `[lints]` hide: code →
    /// count.
    #[serde(skip)]
    pub suppressed: BTreeMap<String, usize>,
}

impl SectionResult {
    /// Its name in the text output: the section's, then the repository
    /// of a `vendor` item that has one.
    pub fn label(&self) -> String {
        match &self.repository {
            Some(id) => format!("{} {id}", self.name.as_str()),
            None => self.name.as_str().to_string(),
        }
    }
}

/// The output of `lunar check --all`.
#[derive(Debug, Clone, Serialize)]
pub struct CheckAll {
    pub schema_version: u32,
    pub strict: bool,
    /// `pass` when no section failed.
    pub status: Status,
    pub sections: Vec<SectionResult>,
    /// The problems that `--allow`, `LUNAR_ALLOW` or `[lints]` hide: code →
    /// count.
    pub suppressed: BTreeMap<String, usize>,
    /// The exemption entries, when the `allow` section ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<allow::Summary>,
}

pub struct Request<'a> {
    /// lunar.lock as the project load read and checked it (empty when
    /// there is none); the pins section checks it.
    pub lock: &'a Lock,
    /// The working trees of `--vendor-dir`, by repository with features;
    /// the sections read every other repository from its local clone or
    /// at its locked commit.
    pub vendor: &'a VendorInput,
    pub strict: bool,
    pub offline: bool,
    /// Empty: every section.
    pub only: &'a [Section],
    /// The UTC date that exemption entries are checked against.
    pub today: Date,
}

pub fn run(project: &Project, home: &Home, request: &Request<'_>) -> Result<CheckAll> {
    let mut sections = Vec::new();
    let mut summary = None;
    for section in Section::ALL {
        if !request.only.is_empty() && !request.only.contains(&section) {
            continue;
        }
        let mut result = match section {
            Section::Vendor => {
                for mut result in vendor_sections(project, home, request.vendor, request.today) {
                    finish(&mut result, request.strict);
                    sections.push(result);
                }
                continue;
            }
            Section::Repositories => continue,
            Section::Lock => lock_section(project, home, request.lock),
            Section::Profiles => profiles_section(project, home, request.vendor),
            Section::Devices => devices_section(project, home, request.vendor),
            Section::Format => format_section(project, home, request.vendor),
            Section::Allow => {
                let (result, found) = allow_section(project, home, request.vendor, request.today);
                summary = found;
                result
            }
            Section::Pins if request.offline => SectionResult {
                name: Section::Pins,
                repository: None,
                status: Status::Skipped,
                input: "project",
                reason: Some("--offline".to_string()),
                errors: 0,
                warnings: 0,
                problems: Vec::new(),
                suppressed: BTreeMap::new(),
            },
            Section::Pins => pins_section(project, home, request.lock),
            Section::Index => index_section(project, home, request.lock),
        };
        finish(&mut result, request.strict);
        sections.push(result);
    }
    let failed = sections.iter().any(|s| s.status == Status::Fail);
    let mut suppressed = BTreeMap::new();
    for section in &sections {
        levels::add_suppressed(&mut suppressed, &section.suppressed);
    }
    Ok(CheckAll {
        schema_version: CHECK_SCHEMA_VERSION,
        strict: request.strict,
        status: if failed { Status::Fail } else { Status::Pass },
        sections,
        suppressed,
        allow: summary,
    })
}

/// Leaves out the hidden problems, counts the rest and sets the status of a
/// section that ran. A section fails on an error; a lint that the
/// adjustments did not lower is one.
fn finish(result: &mut SectionResult, strict: bool) {
    result.problems.retain(|p| {
        if levels::hidden(&p.code) && p.class != Class::Error {
            *result.suppressed.entry(p.code.clone()).or_default() += 1;
            false
        } else {
            true
        }
    });
    result.errors = result
        .problems
        .iter()
        .filter(|p| p.level == Level::Error)
        .count();
    result.warnings = result
        .problems
        .iter()
        .filter(|p| p.level == Level::Warning)
        .count();
    if result.status == Status::Skipped {
        return;
    }
    // A section that could only partly run (a missing tool) still fails on
    // what it did find; with --strict it fails anyway, because a strict run
    // (CI) must not pass on checks that did not run.
    // The `index` section reads the index cache of lunar's user, which a
    // CI runner usually lacks: it is unavailable there, never failed.
    let strict_unavailable =
        strict && result.status == Status::Unavailable && result.name != Section::Index;
    result.status = if result.errors > 0 || strict_unavailable {
        Status::Fail
    } else if result.status == Status::Unavailable {
        Status::Unavailable
    } else {
        Status::Pass
    };
}

fn section(name: Section, input: &'static str) -> SectionResult {
    SectionResult {
        name,
        repository: None,
        status: Status::Pass,
        input,
        reason: None,
        errors: 0,
        warnings: 0,
        problems: Vec::new(),
        suppressed: BTreeMap::new(),
    }
}

fn error_problem(err: &anyhow::Error, subject: Option<String>) -> CheckProblem {
    let report = error_report(err);
    // A command error stops what the section checks; it is an error
    // whatever its code.
    CheckProblem {
        level: Level::Error,
        class: Class::Error,
        downgraded: false,
        subject,
        hint: report.hint,
        next: report.next,
        ..CheckProblem::new(report.code, format!("{err:#}"))
    }
}

/// The `E-PLUGIN-DIRECT` and `E-PLUGIN-REF` lines of the error of profile
/// `name`, each with its own code, file and line: the board file that names
/// a feature, the manifest of the locked commit that names a plugin; and
/// the error of its other lines, `None` when it has none. Nothing is lifted
/// when the error has no such line.
fn binding_problems(err: &anyhow::Error, name: &str) -> (Vec<CheckProblem>, Option<anyhow::Error>) {
    let Some(config) = err.downcast_ref::<ConfigError>() else {
        return (Vec::new(), None);
    };
    let prefix = format!("profile {name}: ");
    let mut rest = Vec::new();
    let lifted = config
        .problems
        .iter()
        .filter_map(|whole| {
            let lifted = binding_problem(config, whole, &prefix, name);
            if lifted.is_none() {
                rest.push(whole.clone());
            }
            lifted
        })
        .collect();
    let rest = (!rest.is_empty()).then(|| {
        anyhow::Error::new(ConfigError {
            problems: rest,
            details: config.details.clone(),
        })
    });
    (lifted, rest)
}

/// The problems of the error `err` of profile `name`: its binding lines
/// with their own codes ([`binding_problems`]), and the rest of the error
/// as one error problem at the profile's file.
fn profile_error_problems(err: anyhow::Error, name: &str) -> Vec<CheckProblem> {
    let (mut problems, rest) = binding_problems(&err, name);
    let rest = if problems.is_empty() { Some(err) } else { rest };
    if let Some(rest) = rest {
        let mut problem = error_problem(&rest, Some(name.to_string()));
        problem.file = Some(format!("profiles/{name}.toml"));
        problems.push(problem);
    }
    problems
}

/// The line `whole` of `config`, the error of profile `name` (`prefix` is
/// its label), as its own problem when it is an `E-PLUGIN-DIRECT` or
/// `E-PLUGIN-REF` line.
fn binding_problem(
    config: &ConfigError,
    whole: &str,
    prefix: &str,
    name: &str,
) -> Option<CheckProblem> {
    let line = whole.strip_prefix(prefix).unwrap_or(whole);
    let (code, rest) = line.split_once(' ')?;
    if code != codes::E_PLUGIN_DIRECT && code != codes::E_PLUGIN_REF {
        return None;
    }
    let rest = rest.strip_prefix("error ")?;
    let (at, message) = rest.split_once(' ')?;
    let (file, number) = match at.rsplit_once(':') {
        Some((file, number)) if number.parse::<usize>().is_ok() => (file, number.parse().ok()),
        _ => (at, None),
    };
    Some(CheckProblem {
        level: Level::Error,
        class: Class::Error,
        downgraded: false,
        subject: Some(name.to_string()),
        file: Some(file.to_string()),
        line: number,
        hint: config.details.hint.clone(),
        next: config.details.next.clone(),
        ..CheckProblem::new(code, message.to_string())
    })
}

/// Whether `problem` is the N-OFF of a plugin's `requires`, which a
/// plugin.toml carries (a feature's carries its manifest.toml, a vendor's
/// its vendor.toml).
fn is_plugin_note(problem: &Problem) -> bool {
    problem.code == codes::N_OFF
        && Path::new(&problem.file).file_name()
            == Some(std::ffi::OsStr::new(crate::plugin::MANIFEST_FILE))
}

/// The source scan of the features `ids` of `index` in the tree `root`.
type ScanFn<'a> = dyn Fn(&Path, &VendorIndex, &[String]) -> Result<Scanned> + 'a;

/// The `vendor` items: one for lunar's repository in a project with no
/// other repository with features (as it always was), whatever vendors
/// without features it has; otherwise one per repository with features,
/// each with its `repository`, and the `repositories` item that composes
/// their working trees.
fn vendor_sections(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    today: Date,
) -> Vec<SectionResult> {
    let scan = |root: &Path, index: &VendorIndex, ids: &[String]| {
        source_scan::scan_tree(project, home, root, index, ids.iter().map(String::as_str))
    };
    let lunar_alone = || vendor_section_with(project, home, input.lunar(), today, &scan);
    if !vendor::has_other_repositories(project) {
        return vec![lunar_alone()];
    }
    // The shape of the output follows the kinds of the entries: vendors
    // without features leave it as it is with lunar's repository alone.
    // An entry whose kind cannot be read is no item: the item of each
    // known repository names it in a note.
    let repositories = match vendor::repositories(project, home, input) {
        Ok(repositories) if !repositories.several() => return vec![lunar_alone()],
        Ok(repositories) => repositories,
        Err(err) => {
            let mut result = section(Section::Vendor, input_name(input));
            result.problems.push(error_problem(&err, None));
            return vec![result];
        }
    };
    let mut out = Vec::new();
    for id in &repositories.known {
        let tree = input.tree(id);
        let mut result = section(
            Section::Vendor,
            if tree.is_some() {
                "vendor-dir"
            } else {
                "workdir"
            },
        );
        result.repository = Some(id.clone());
        match vendor::select(project, home, input, id, tree) {
            Ok(selected) => {
                repository_checks(project, home, input, &selected, today, &scan, &mut result)
            }
            Err(err) => {
                result.status = Status::Unavailable;
                result.reason = Some(format!("{err:#}"));
            }
        }
        out.push(result);
    }
    out.push(repositories_section(project, home, input, &repositories));
    out
}

/// What a section that reads the vendor read: `vendor-dir` with a
/// working tree of `--vendor-dir`, `workdir` otherwise.
fn input_name(input: &VendorInput) -> &'static str {
    if input.is_locked() {
        "workdir"
    } else {
        "vendor-dir"
    }
}

/// The `vendor` item of lunar's repository read from `dir`
/// (`--vendor-dir`, else the local clone), with the source checks' facts
/// from `scan`.
fn vendor_section_with(
    project: &Project,
    home: &Home,
    dir: Option<&Path>,
    today: Date,
    scan: &ScanFn<'_>,
) -> SectionResult {
    let mut result = section(
        Section::Vendor,
        if dir.is_some() {
            "vendor-dir"
        } else {
            "workdir"
        },
    );
    let input = match dir {
        Some(dir) => VendorInput::dir(dir),
        None => VendorInput::locked(),
    };
    match vendor::select(project, home, &input, crate::config::LUNAR_VENDOR, dir) {
        Ok(selected) => {
            repository_checks(project, home, &input, &selected, today, scan, &mut result)
        }
        Err(err) => {
            result.status = Status::Unavailable;
            result.reason = Some(format!("{err:#}"));
        }
    }
    result
}

/// The checks of `lunar vendor check` of the repository `selected`
/// ([`vendor::check_selected`]), then the source checks of its Rust
/// features on the index that check read ([`rust_sources`]), into
/// `result`. In a project with several repositories with features (an
/// item with its `repository`), source checks that cannot run make the
/// item `unavailable`; with lunar's repository alone the item is what it
/// always was.
fn repository_checks(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    selected: &vendor::Selected,
    today: Date,
    scan: &ScanFn<'_>,
    result: &mut SectionResult,
) {
    let several = result.repository.is_some();
    let index = match vendor::check_selected(project, home, input, selected, &[], None) {
        Ok((check, index)) => {
            // What `vendor check` hid is counted here too, except the notes,
            // which this section leaves out anyway.
            for (code, count) in &check.suppressed {
                if problem::class_of(code) != Some(Class::Note) {
                    *result.suppressed.entry(code.clone()).or_default() += count;
                }
            }
            for feature in &check.features {
                for problem in &feature.problems {
                    // Kernel symbols are never checked here: no --source.
                    // A plugin's N-OFF stays: what its requires turn off
                    // or leave to the build is known only here without a
                    // profile. So does a repository with features that
                    // could not be read beside this one.
                    if problem.level == Level::Note
                        && !is_plugin_note(problem)
                        && !(several && check.is_unread_repository(problem))
                    {
                        continue;
                    }
                    result.problems.push(CheckProblem {
                        vendor: feature.vendor.clone(),
                        subject: (!feature.id.is_empty()).then(|| feature.id.clone()),
                        ..CheckProblem::of(problem.clone())
                    });
                }
            }
            index
        }
        Err(err) => {
            result.problems.push(error_problem(&err, None));
            None
        }
    };
    let index = match index {
        Some(index) => index,
        // With lunar's repository alone, the source checks index the tree
        // again, and a tree that does not index has nothing for them, as
        // it always was.
        None if !several => match VendorIndex::from_dir_report(&selected.root) {
            Ok(Ok(index)) => index,
            Ok(Err(_)) => return,
            Err(err) => {
                result.problems.push(error_problem(&err, None));
                return;
            }
        },
        None => {
            // The source checks need the index: they did not run.
            result.status = Status::Unavailable;
            result.reason =
                Some("the Rust source checks did not run: the tree cannot be indexed".to_string());
            return;
        }
    };
    match rust_sources(&selected.root, &index, selected.id(), today, scan) {
        Ok(found) => {
            for problem in found {
                // The manifest check reports registration problems in the same words,
                // and a file it cannot parse with the path in front.
                let repeated = result.problems.iter().any(|p| {
                    p.code == problem.code
                        && p.subject == problem.subject
                        && (p.message == problem.message
                            || problem.message.ends_with(&format!(": {}", p.message)))
                });
                if !repeated {
                    result.problems.push(problem);
                }
            }
        }
        Err(err) => result.problems.push(error_problem(&err, None)),
    }
}

/// The `repositories` item, in a project with several repositories with
/// features: the working tree of each (`--vendor-dir`, else its local
/// clone) composed into one index, as the next `lunar vendor lock` checks
/// them ([`VendorIndex::compose`] and the project's vendor graph). A
/// repository that cannot be read makes the item `unavailable`.
fn repositories_section(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    repositories: &vendor::Repositories,
) -> SectionResult {
    let mut result = section(Section::Repositories, input_name(input));
    let mut parts = Vec::new();
    let mut unread = Vec::new();
    // An entry whose kind cannot be read is left out with a note; the
    // known repositories are composed without the checks that need every
    // repository, as `vendor check` composes them.
    for (id, why) in &repositories.unknown {
        result.problems.push(CheckProblem {
            subject: Some(format!("vendor {id}")),
            file: Some(LOCK_FILE.to_string()),
            ..CheckProblem::new(
                codes::N_UNCHECKED,
                format!(
                    "repository {id} is not composed with the others, so the checks across repositories with it are skipped: {why}"
                ),
            )
        });
    }
    for id in &repositories.known {
        let part = vendor::select(project, home, input, id, input.tree(id))
            .and_then(|selected| vendor::tree_part(&selected));
        match part {
            Ok(part) => parts.push(part),
            Err(err) => unread.push(format!("{id}: {err:#}")),
        }
    }
    if !unread.is_empty() {
        result.status = Status::Unavailable;
        result.reason = Some(format!(
            "the repositories are not composed: {}",
            unread.join("; ")
        ));
        return result;
    }
    let partial = !repositories.unknown.is_empty();
    let composed = if partial {
        VendorIndex::compose_partial(parts)
    } else {
        VendorIndex::compose(parts)
    };
    match composed {
        // The vendor graph needs every repository.
        Ok(Ok(_)) if partial => {}
        Ok(Ok(mut index)) => match crate::build::vendor_graph::report(project, home, &mut index) {
            Ok(found) => result
                .problems
                .extend(found.into_iter().map(CheckProblem::of)),
            Err(err) => result.problems.push(error_problem(&err, None)),
        },
        Ok(Err(problems)) => result
            .problems
            .extend(problems.into_iter().map(CheckProblem::of)),
        Err(err) => result.problems.push(error_problem(&err, None)),
    }
    result
}

/// The lock audit ([`crate::build::vendor_graph::audit`]): the `scope` of
/// each plugin row of lunar.lock against what the locked commits give,
/// whatever the working tree or `--vendor-dir` holds. A locked commit that
/// cannot be read makes the section `unavailable`.
fn lock_section(project: &Project, home: &Home, lock: &Lock) -> SectionResult {
    let mut result = section(Section::Lock, "locked");
    match crate::build::vendor_graph::audit(project, home, lock) {
        Ok(found) => result.problems = found.iter().map(lock_mismatch).collect(),
        Err(err) => {
            result.status = Status::Unavailable;
            result.reason = Some(format!("{err:#}"));
        }
    }
    result
}

/// The `vendor.lock_mismatch` error of `mismatch`, as `lunar check --all`
/// and `lunar vendor check` report it.
pub fn lock_mismatch(mismatch: &crate::build::vendor_graph::ScopeMismatch) -> CheckProblem {
    CheckProblem {
        level: Level::Error,
        class: Class::Error,
        downgraded: false,
        subject: Some(format!("plugin {}", mismatch.plugin)),
        file: Some(LOCK_FILE.to_string()),
        hint: Some(
            "lunar.lock is the record of what was approved: run `lunar vendor lock` (in a terminal, to confirm a wider scope) rather than edit it"
                .to_string(),
        ),
        next: vec!["lunar vendor lock".to_string()],
        ..CheckProblem::new("vendor.lock_mismatch", mismatch.message())
    }
}

/// The source checks of every Rust feature in the vendor tree `root`: the
/// unsafe and raw binding budgets (`E-BUDGET`, and `W-BUDGET-SLACK` for raw bindings), the
/// source rules, the macro style, the kernel paths of features and of lunar's
/// public interface (`E-RUST`), C types from `core::ffi` (`W-CORE-FFI`) and the
/// order of the items (`W-RUST-ORDER`), with the entries of each vendor's `allow/`, and the
/// names with a redundant `lunar_` prefix of every feature (`W-LUNAR-PREFIX`). What
/// is wrong with the entries themselves is the `allow` section's. `index`
/// is the index that `vendor check` checked; in an index of several
/// repositories, only the features of `repo` are checked.
fn rust_sources(
    root: &Path,
    index: &VendorIndex,
    repo: &str,
    today: Date,
    scan: &ScanFn<'_>,
) -> Result<Vec<CheckProblem>> {
    // In an index of several repositories, the features and the allow/ of
    // the repository `repo`, whose tree `root` is.
    let several = index.parts().len() > 1;
    let ids: Vec<String> = index
        .features
        .keys()
        .filter(|id| !several || index.repository_of(id) == repo)
        .cloned()
        .collect();
    let vendors = match index.parts().iter().find(|part| part.repo == repo) {
        Some(part) if several => allow::part_vendors(index, part),
        _ => allow::vendors_of(index),
    };
    let (entries, _) = allow::vendor_entries(
        root,
        &vendors,
        &|id| index.vendor_of(id).to_string(),
        allow::ProviderScope::of_index(index),
        today,
    )?;
    // An expired entry exempts nothing; the allow section reports it.
    let entries = allow::in_force(entries, today);
    let scanned = scan(root, index, &ids)?;
    let mut problems = Vec::new();
    for id in &ids {
        let dir = root.join(id);
        let vendor = Some(index.vendor_of(id).to_string());
        let problem = |p: Problem| CheckProblem {
            vendor: vendor.clone(),
            subject: Some(id.clone()),
            ..CheckProblem::of(p)
        };
        // A feature that cannot be read is its own problem, not the end of the scan. It
        // keeps the code its error names, so that the manifest check's report of the same
        // file is not repeated, and is E-RUST otherwise.
        let unreadable = |err: anyhow::Error| {
            problem(Problem::new(
                explicit_code(&err).unwrap_or(codes::E_RUST),
                Some(id),
                id.as_str(),
                format!("{err:#}"),
            ))
        };
        // An answer that left out a kind of fact is not judged: one
        // problem for the feature, whatever reads that kind.
        if let Some(failed) = scanned.unit_problem(id) {
            problems.push(unreadable(failed.error()));
            continue;
        }
        if allow::find(&entries, allow::MACRO_STYLE, id).is_none() {
            match scanned.macro_style(id) {
                Ok(None) => {}
                Ok(Some(err)) => problems.push(unreadable(err)),
                Err(failed) => problems.push(unreadable(failed.error())),
            }
        }
        // A budget the allow section rejects (one that leaves its reasons out without an
        // FFI boundary, say) exempts nothing here either.
        let budget = allow::find(&entries, allow::UNSAFE, id)
            .filter(|entry| unsafe_source::eligible(entry, &dir));
        match scanned.unsafe_scan(id, budget) {
            Ok(scan) => problems.extend(scan.problems.into_iter().map(problem)),
            Err(failed) => problems.push(unreadable(failed.error())),
        }
        match scanned.paths(id, &entries) {
            Ok(paths) => {
                problems.extend(paths.problems.into_iter().map(problem));
                if let Some(err) = paths.findings_broken {
                    problems.push(unreadable(err));
                }
            }
            Err(failed) => problems.push(unreadable(failed.error())),
        }
        let reported = [scanned.rust_order(id), scanned.lunar_prefix(id)]
            .into_iter()
            .chain(scanned.other_gates(id));
        for found in reported {
            match found {
                Ok(found) => problems.extend(found.into_iter().map(problem)),
                Err(failed) => problems.push(unreadable(failed.error())),
            }
        }
    }
    Ok(problems)
}

fn profiles_section(project: &Project, home: &Home, input: &VendorInput) -> SectionResult {
    let mut result = section(Section::Profiles, locked_name(input));
    let input = input.clone();
    let mut audit = profile_lint::Audit::default();
    for name in project.profiles.keys() {
        match show::resolve_with(project, home, name, &input, &mut |inspect| {
            audit.check(project, inspect)
        }) {
            Ok(resolved) => {
                for (code, count) in resolved.suppressed {
                    *result.suppressed.entry(code).or_default() += count;
                }
                for warning in resolved.warnings {
                    let code = warning_code(&warning)
                        .unwrap_or("profile.warning")
                        .to_string();
                    let message = finding_message(&warning).to_string();
                    result.problems.push(CheckProblem {
                        subject: Some(name.clone()),
                        file: Some(format!("profiles/{name}.toml")),
                        ..CheckProblem::new(code, message)
                    });
                }
            }
            Err(err) => {
                result.problems.extend(profile_error_problems(err, name));
            }
        }
    }
    result.problems.extend(audit.findings().map(|problem| {
        let subject = problem
            .file
            .strip_prefix("profiles/")
            .and_then(|name| name.strip_suffix(".toml"))
            .map(str::to_owned);
        CheckProblem {
            subject,
            ..CheckProblem::of(problem)
        }
    }));
    result
}

/// A warning of a merge or plan without the code and level it was formatted
/// with (`<code> <level> <file> <message>` -> `<file> <message>`): the line of
/// `check --all` prints them itself.
pub fn finding_message(text: &str) -> &str {
    let Some(code) = warning_code(text) else {
        return text;
    };
    let rest = text[text.find(code).unwrap_or(0) + code.len()..].trim_start_matches(':');
    let rest = rest.trim_start();
    for level in ["error ", "warning ", "note "] {
        if let Some(after) = rest.strip_prefix(level) {
            return after.trim_start();
        }
    }
    rest
}

/// The code a warning of a merge or plan starts with: a problem code
/// (`E-…`, `W-…`, `N-…`, reported as a warning or note) or a configuration
/// warning code such as `config.deprecated`.
pub fn warning_code(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?.trim_end_matches(':');
    let problem = first.len() > 2
        && matches!(&first[..2], "E-" | "W-" | "N-")
        && first[2..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-');
    (problem || first == show::CONFIG_DEPRECATED).then_some(first)
}

/// What a section that reads the locked commits read: `vendor-dir` with
/// a working tree of `--vendor-dir`, `locked` otherwise.
fn locked_name(input: &VendorInput) -> &'static str {
    if input.is_locked() {
        "locked"
    } else {
        "vendor-dir"
    }
}

fn devices_section(project: &Project, home: &Home, input: &VendorInput) -> SectionResult {
    let mut result = section(Section::Devices, locked_name(input));
    let devices = project.devices.list().devices;
    // The boot checks read the manifests of the selected features; without
    // the vendor source they do not run, and the merges are still checked.
    let index = (!devices.is_empty()).then(|| {
        vendor::derivation_index(project, home, input).map_err(|err| {
            err.to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        })
    });
    for device in devices {
        for branch in device.branches {
            let subject = format!("{}/{}", device.id, branch.branch);
            let file = Some(device_file(&device.id));
            if let Some(Err(why)) = &index {
                let message = format!(
                    "the boot requirements of the features are not checked: the vendor source cannot be read: {why}"
                );
                result.problems.push(CheckProblem {
                    subject: Some(subject.clone()),
                    file: file.clone(),
                    ..CheckProblem::new(codes::N_UNCHECKED, message)
                });
            }
            // One merge per stock file, so the OEM OS version and stock
            // layers are checked too. A warning or error every merge gives
            // is reported once for the device; one that only some give is
            // reported for each of those stock files.
            let merges = match project
                .devices
                .resolve_each_stock(&device.id, &branch.branch)
            {
                Ok(merges) => merges,
                Err(err) => {
                    let mut problem = error_problem(&err.into(), Some(subject.clone()));
                    problem.file = file.clone();
                    result.problems.push(problem);
                    continue;
                }
            };
            let mut warnings = Vec::new();
            let mut errors = Vec::new();
            for merge in merges {
                match merge.result {
                    Ok(resolved) => {
                        let mut found = resolved.warnings.clone();
                        if let Some(Ok(index)) = &index {
                            match boot::check_merge(&project.devices, home, index, &resolved) {
                                Ok(report) => {
                                    found.extend(report.problems.iter().map(ToString::to_string))
                                }
                                Err(err) => found.push(format!("{err:#}")),
                            }
                        }
                        warnings.push((merge.stock, found));
                    }
                    Err(err) => errors.push((merge.stock, vec![ErrorText(err)])),
                }
            }
            let subjects = |stocks: Option<Vec<String>>| -> Vec<String> {
                match stocks {
                    None => vec![subject.clone()],
                    Some(stocks) => stocks.iter().map(|s| format!("{subject}/{s}")).collect(),
                }
            };
            for (ErrorText(err), stocks) in per_stock(errors) {
                for subject in subjects(stocks) {
                    let mut problem = error_problem(&err.clone().into(), Some(subject));
                    problem.file = file.clone();
                    result.problems.push(problem);
                }
            }
            for (warning, stocks) in per_stock(warnings) {
                for subject in subjects(stocks) {
                    result.problems.push(CheckProblem {
                        subject: Some(subject),
                        file: file.clone(),
                        ..CheckProblem::new(
                            warning_code(&warning).unwrap_or("device.warning"),
                            finding_message(&warning).to_string(),
                        )
                    });
                }
            }
        }
    }
    result
}

/// A merge error compared by its text, so the same error from several
/// stock files is reported once.
struct ErrorText(ConfigError);

impl PartialEq for ErrorText {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

/// The last `lines` lines of a script's output.
fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// What running a check script found.
#[derive(Debug)]
enum ScriptOutcome {
    Pass,
    /// The script reported problems or failed, and the `tool.missing`
    /// warnings of any tools it also reported missing (a check script runs
    /// what it can and reports its findings even when a tool is missing).
    Fail(CheckProblem, Vec<CheckProblem>),
    /// The script, or the program that runs it, needs tools that are not
    /// installed: their names and one `tool.missing` warning each.
    Missing(Vec<String>, Vec<CheckProblem>),
}

/// The `tool.missing` problem of `tool`, found by running `command`.
fn missing_tool(tool: &str, subject: &str, command: &str) -> CheckProblem {
    CheckProblem {
        subject: Some(subject.to_string()),
        hint: Some(devtools::install_hint(tool)),
        next: vec!["lunar doctor".to_string(), command.to_string()],
        ..CheckProblem::new(
            "tool.missing",
            format!("{subject}: `{command}` needs {tool}, which is not installed"),
        )
    }
}

/// The exit status of a check script that ran and found problems (the
/// convention of the vendor's `scripts/format/check.py`); it may also have
/// reported missing tools.
const FINDINGS_EXIT: i32 = 3;

/// The formatting command of check command `command`: without `--check`.
fn fix_command(command: &str) -> String {
    command
        .split_whitespace()
        .filter(|word| *word != "--check")
        .collect::<Vec<_>>()
        .join(" ")
}

/// Judges a finished script from its exit status and output. A script that
/// exits with [`devtools::MISSING_TOOL_EXIT`] could not run because a tool
/// is missing; the `missing tool: <name>` lines name the tools.
fn judge_script(code: Option<i32>, text: &str, subject: &str, command: &str) -> ScriptOutcome {
    match code {
        Some(0) => ScriptOutcome::Pass,
        Some(devtools::MISSING_TOOL_EXIT) => {
            let tools = devtools::missing_tools(text);
            if tools.is_empty() {
                // A shell reports a command it cannot find with 127 too.
                let mut problem = missing_tool("a tool", subject, command);
                problem.message = format!(
                    "{subject}: `{command}` stopped on a missing command:\n{}",
                    tail(text, 10)
                );
                problem.hint = Some(
                    "install the command named in the output, then run `lunar doctor`".to_string(),
                );
                return ScriptOutcome::Missing(vec!["a command".to_string()], vec![problem]);
            }
            let problems = tools
                .iter()
                .map(|tool| missing_tool(tool, subject, command))
                .collect();
            ScriptOutcome::Missing(tools, problems)
        }
        Some(FINDINGS_EXIT) => ScriptOutcome::Fail(
            CheckProblem {
                subject: Some(subject.to_string()),
                hint: Some(format!(
                    "run `{}` to fix what it reports",
                    fix_command(command)
                )),
                next: vec![command.to_string()],
                ..CheckProblem::new(
                    codes::W_FMT,
                    format!(
                        "{command} found unformatted or misformatted sources:\n{}",
                        tail(text, 40)
                    ),
                )
            },
            devtools::missing_tools(text)
                .iter()
                .map(|tool| missing_tool(tool, subject, command))
                .collect(),
        ),
        _ => ScriptOutcome::Fail(
            CheckProblem {
                subject: Some(subject.to_string()),
                hint: Some(
                    "run the command shown to see the whole output and fix what it reports"
                        .to_string(),
                ),
                next: vec![command.to_string()],
                ..CheckProblem::new(
                    "check.script_failed",
                    format!(
                        "{command} exited with {}:\n{}",
                        code.map_or("a signal".to_string(), |c| c.to_string()),
                        tail(text, 40)
                    ),
                )
            },
            devtools::missing_tools(text)
                .iter()
                .map(|tool| missing_tool(tool, subject, command))
                .collect(),
        ),
    }
}

/// Runs `program` with `args` in `cwd`; `Err` with the reason when it
/// cannot start for another reason than a missing program.
fn run_script(
    cwd: &Path,
    program: &Path,
    args: &[&str],
    env: &[(&str, &Path)],
    subject: &str,
    line: &str,
) -> std::result::Result<ScriptOutcome, String> {
    let name = program.display().to_string();
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ScriptOutcome::Missing(
                vec![name.clone()],
                vec![missing_tool(&name, subject, line)],
            ));
        }
        Err(err) => return Err(format!("cannot run {name}: {err}")),
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut outcome = judge_script(output.status.code(), &text, subject, line);
    if let ScriptOutcome::Fail(problem, _) = &mut outcome {
        problem.file = args
            .first()
            .filter(|a| a.ends_with(".sh") || a.ends_with(".py"))
            .map(|a| a.to_string());
    }
    Ok(outcome)
}

/// The program that runs this lunar again: `/proc/self/exe`, the file this
/// process runs whatever its path now names (a check started from an
/// installed lunar runs that one), else the path of the executable.
fn running_lunar() -> Option<PathBuf> {
    let link = Path::new("/proc/self/exe");
    if link.exists() {
        return Some(link.to_path_buf());
    }
    std::env::current_exe().ok()
}

/// What a child that is not lunar runs as this lunar: `/proc/<pid>/exe`
/// (`/proc/self` would be the child itself).
fn running_lunar_for_children() -> Option<PathBuf> {
    let link = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
    link.exists().then_some(link)
}

/// One tree that the format section checks, and how.
struct FormatRun {
    /// `project` or `vendor` (lunar's repository).
    name: String,
    root: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    /// The command as the problem's `next` shows it.
    shown: &'static str,
}

fn format_section(project: &Project, home: &Home, input: &VendorInput) -> SectionResult {
    let mut result = section(Section::Format, input_name(input));
    // A project with its own scripts/fmt.sh checks itself with it; any other project's TOML
    // files are checked by `lunar fmt --check`, with the project's tombi.toml. The vendor tree
    // runs its own scripts/fmt.sh, whose TOML step runs `$LUNAR fmt --check`: this lunar, so
    // that a check needs no build repository.
    let Some(lunar) = running_lunar() else {
        result.status = Status::Unavailable;
        result.reason = Some("cannot find the running lunar".to_string());
        return result;
    };
    let lunar_for_vendor = running_lunar_for_children().unwrap_or_else(|| lunar.clone());
    let script = |root: &Path| FormatRun {
        name: String::new(),
        root: root.to_path_buf(),
        program: PathBuf::from("sh"),
        args: vec!["scripts/fmt.sh".to_string(), "--check".to_string()],
        shown: "sh scripts/fmt.sh --check",
    };
    let project_run = if project.root.join("scripts/fmt.sh").is_file() {
        FormatRun {
            name: "project".to_string(),
            ..script(&project.root)
        }
    } else {
        FormatRun {
            name: "project".to_string(),
            root: project.root.clone(),
            program: lunar.clone(),
            args: vec!["fmt".to_string(), "--check".to_string()],
            shown: "lunar fmt --check",
        }
    };
    let mut runs = vec![project_run];
    if let Ok(root) = vendor::tree_to_read(project, input.lunar()) {
        runs.push(FormatRun {
            name: "vendor".to_string(),
            ..script(&root)
        });
    }
    let mut ran = 0;
    let mut missing = false;
    let mut reasons = Vec::new();
    // lunar runs no script of another repository with features. Nor does it
    // run `lunar fmt --check` in its tree: that runs tombi, which reads the
    // tree's tombi.toml. Each such repository gets a note; a repository
    // that cannot be listed or read leaves the section incomplete. An
    // entry whose kind cannot be read gets a note beside another
    // repository with features, and nothing with lunar's repository alone.
    if vendor::has_other_repositories(project) {
        match vendor::repositories(project, home, input) {
            Ok(repositories) if !repositories.several() => {}
            Ok(repositories) => {
                for id in repositories
                    .known
                    .iter()
                    .filter(|id| *id != crate::config::LUNAR_VENDOR)
                {
                    let read = vendor::select(project, home, input, id, input.tree(id));
                    if let Err(err) = read {
                        missing = true;
                        reasons.push(format!("vendor {id}: {err:#}"));
                    }
                    result.problems.push(CheckProblem {
                        subject: Some(format!("vendor {id}")),
                        ..CheckProblem::new(
                            codes::N_UNCHECKED,
                            format!(
                                "the formatter of repository {id} is not run: lunar does not run the scripts of another repository"
                            ),
                        )
                    });
                }
                for (id, why) in &repositories.unknown {
                    result.problems.push(CheckProblem {
                        subject: Some(format!("vendor {id}")),
                        ..CheckProblem::new(
                            codes::N_UNCHECKED,
                            format!("the formatter of vendor {id} is not run: {why}"),
                        )
                    });
                }
            }
            Err(err) => {
                missing = true;
                reasons.push(format!(
                    "the repositories with features cannot be listed: {err:#}"
                ));
            }
        }
    }
    for FormatRun {
        name,
        root,
        program,
        args,
        shown,
    } in runs
    {
        if program.as_os_str() == "sh" {
            let script = root.join(&args[0]);
            if !script.is_file() {
                reasons.push(format!("{name}: {} does not exist", script.display()));
                continue;
            }
        }
        let env: Vec<(&str, &Path)> = if name.starts_with("vendor") {
            vec![(LUNAR_ENV, lunar_for_vendor.as_path())]
        } else {
            Vec::new()
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_script(&root, &program, &args, &env, &name, shown) {
            Ok(ScriptOutcome::Pass) => ran += 1,
            Ok(ScriptOutcome::Fail(problem, missing_tools)) => {
                ran += 1;
                // Findings and a missing tool: what the tool would check was
                // not checked, whatever level the findings have.
                if !missing_tools.is_empty() {
                    missing = true;
                    reasons.push(format!("{name}: a tool is missing"));
                }
                result.problems.push(problem);
                result.problems.extend(missing_tools);
            }
            Ok(ScriptOutcome::Missing(tools, problems)) => {
                reasons.push(format!("{name}: missing {}", tools.join(", ")));
                missing = true;
                result.problems.extend(problems);
            }
            Err(reason) => reasons.push(format!("{name}: {reason}")),
        }
    }
    if ran == 0 || missing {
        result.status = Status::Unavailable;
    }
    if !reasons.is_empty() {
        result.reason = Some(reasons.join("; "));
    }
    result
}

/// Reads and checks every exemption entry of the build repository and of
/// the vendor tree; the summary is `None` when nothing could be read.
fn allow_section(
    project: &Project,
    home: &Home,
    input: &VendorInput,
    today: Date,
) -> (SectionResult, Option<allow::Summary>) {
    let mut result = section(Section::Allow, input_name(input));
    let (collected, unread) = match allow::read_all(project, home, input, today) {
        Ok(read) => read,
        Err(err) => {
            result.problems.push(error_problem(&err, None));
            return (result, None);
        }
    };
    if let Some(reason) = unread {
        // The build repository's entries are still checked.
        result.status = Status::Unavailable;
        result.reason = Some(format!("vendor entries not read: {reason}"));
    }
    for (vendor, problem) in collected.problems {
        result.problems.push(CheckProblem {
            vendor,
            next: vec!["lunar allow list".to_string()],
            ..CheckProblem::of(problem)
        });
    }
    let mut summary = allow::summary(
        &collected.entries,
        today,
        project.config.allow.review_after_date(),
    );
    // An entry close to expiry is a note like any other finding: the level
    // rules can raise it or hide it, and `finish` counts a hidden one.
    for soon in &summary.expiring {
        result.problems.push(CheckProblem {
            vendor: soon.entry.vendor.clone(),
            subject: Some(soon.entry.label()),
            file: Some(soon.entry.file.clone()),
            line: soon.entry.line,
            next: vec!["lunar allow list".to_string()],
            ..CheckProblem::new(
                codes::N_ALLOW_EXPIRING,
                format!(
                    "{} expires in {} day(s)",
                    soon.entry.label(),
                    soon.days_left
                ),
            )
        });
    }
    if levels::hidden(codes::N_ALLOW_EXPIRING) {
        summary.expiring.clear();
    }
    (result, Some(summary))
}

fn pins_section(project: &Project, home: &Home, lock: &Lock) -> SectionResult {
    let mut result = section(Section::Pins, "project");
    result.problems.extend(tool_pin_note(lock));
    if !project.root.join(LOCK_FILE).is_file() {
        result.status = Status::Unavailable;
        result.reason = Some(format!("{LOCK_FILE} does not exist"));
        return result;
    }
    let found = match pins::pins(lock, &project.config) {
        Ok(found) => found,
        Err(err) => {
            result.problems.push(error_problem(&err.into(), None));
            return result;
        }
    };
    if found.is_empty() {
        return result;
    }
    if !pins::git_available() {
        result.status = Status::Unavailable;
        result.reason = Some("missing git".to_string());
        result
            .problems
            .push(missing_tool("git", "pins", "lunar check --all --only pins"));
        return result;
    }
    let tmp = match home.tmp_dir() {
        Ok(tmp) => tmp,
        Err(err) => {
            result.status = Status::Unavailable;
            result.reason = Some(format!("{err:#}"));
            return result;
        }
    };
    // git is there, so a failure to set up the temporary repository is an
    // error of the section, not a check that could not run.
    let checked = match pins::check(&tmp, &found) {
        Ok(checked) => checked,
        Err(err) => {
            // A command error stops the section; it is an error.
            result.problems.push(CheckProblem {
                level: Level::Error,
                class: Class::Error,
                downgraded: false,
                hint: Some("fix the cause shown (git, its configuration, or LUNAR_HOME/tmp), then run the check again".to_string()),
                next: vec!["lunar check --all --only pins".to_string()],
                ..CheckProblem::new(
                    "runtime.failed",
                    format!(
                        "pins: cannot set up the temporary repository below {}: {}",
                        tmp.display(),
                        display_text(&format!("{err:#}"))
                    ),
                )
            });
            return result;
        }
    };
    for (pin, state) in checked {
        let short = &pin.commit[..pin.commit.len().min(12)];
        let (code, why, hint) = match &state {
            pins::State::Ok | pins::State::Behind => continue,
            pins::State::Unreachable(why) => (
                "pins.unreachable",
                why.clone(),
                "the ref no longer reaches the pinned commit (a force push or a deleted ref): lock a commit that the ref has, or restore the ref",
            ),
            pins::State::Unreadable(why) => (
                "pins.remote_unreadable",
                why.clone(),
                "check the network and the credentials for the repository, then run the check again",
            ),
        };
        result.problems.push(CheckProblem {
            subject: Some(pin.at.clone()),
            file: Some(LOCK_FILE.to_string()),
            hint: Some(hint.to_string()),
            next: vec!["lunar check --all --only pins".to_string()],
            ..CheckProblem::new(
                code,
                format!(
                    "{}: {short} from {} of {}: {}",
                    pin.at,
                    pin.reference,
                    pin.url,
                    display_text(&why)
                ),
            )
        });
    }
    result
}

/// The `index` section: each vendor of lunar.toml with a tag whose URL a
/// cached index lists, against what the index pins (the cache only, never
/// the network). The locked commit of the tag must be the pinned one, and
/// the indexes must agree on it (`E-VENDOR-INDEX`); a yanked release is
/// `W-VENDOR-YANKED`. Skipped when no vendor has a tag (there is nothing
/// to check); unavailable, naming them, when a tag could not be checked:
/// the cache cannot be read, or no index lists the vendor or its tag.
pub(crate) fn index_section(project: &Project, home: &Home, lock: &Lock) -> SectionResult {
    use crate::build::vendor_index::{Pinned, TagAsker, cached, disagreement, pinned, tag_way};
    let mut result = section(Section::Index, "locked");
    let tagged: Vec<_> = project
        .config
        .single_vendors()
        .into_iter()
        .filter_map(|entry| entry.tag.as_deref().map(|tag| (entry, tag)))
        .collect();
    if tagged.is_empty() {
        result.status = Status::Skipped;
        result.reason = Some("no vendor of lunar.toml has a tag".to_string());
        return result;
    }
    let indexes = match home.tmp_dir() {
        Ok(tmp) => cached(project, &tmp),
        Err(err) => Err(format!("{err:#}")),
    };
    let mut unchecked = Vec::new();
    for (entry, tag) in tagged {
        let (vendor, release) = match pinned(&indexes, &entry.url, tag) {
            Pinned::Listed { vendor, release } => (vendor, release),
            Pinned::Unlisted(why) => {
                unchecked.push(format!("vendor {}: {why}", entry.id));
                continue;
            }
        };
        let problem = |code: &str, message: String| {
            let mut problem = CheckProblem::new(code, message);
            problem.vendor = Some(entry.id.clone());
            problem.file = Some(LOCK_FILE.to_string());
            problem.next = vec![format!("lunar vendor info {}", vendor.listing())];
            problem
        };
        // The locked commit of this tag; a row of another tag or none is
        // reported where the lock is read (`vendor.lock_mismatch`,
        // `vendor.not_locked`), and the indexes are still asked to agree.
        let locked = lock
            .vendor(&entry.id)
            .filter(|row| row.tag.as_deref() == Some(tag))
            .map(|row| row.commit.as_str());
        if let Some(why) = disagreement(vendor, release, locked.unwrap_or(&release.commit)) {
            let mut found = problem(
                codes::E_VENDOR_INDEX,
                format!(
                    "vendor {}: {why}; lunar.lock locks tag {tag} at {}",
                    entry.id,
                    locked.unwrap_or("no commit")
                ),
            );
            found.hint = Some(
                "lock a release that the indexes checked, or ask the index's maintainers"
                    .to_string(),
            );
            // The release of this tag, not the latest one.
            let way = tag_way(
                &indexes,
                entry,
                &crate::build::vendor::entry_dir(project, entry),
                tag,
                TagAsker::Locked,
            );
            for (at, next) in way.next.into_iter().enumerate() {
                if !found.next.contains(&next) {
                    found.next.insert(at, next);
                }
            }
            result.problems.push(found);
        }
        if let Some(yank) = &release.yanked {
            let mut found = problem(
                codes::W_VENDOR_YANKED,
                format!(
                    "vendor {}: index {} yanks release {tag} of {}: {}",
                    entry.id,
                    yank.index,
                    vendor.listing(),
                    yank.reason
                ),
            );
            found.hint = Some("move to a release that is not yanked".to_string());
            found
                .next
                .insert(0, format!("lunar vendor update {}", entry.id));
            result.problems.push(found);
        }
    }
    // Errors fail the section whatever else it could not check.
    if !unchecked.is_empty() {
        result.reason = Some(format!("not checked: {}", unchecked.join("; ")));
        result.status = Status::Unavailable;
    }
    result
}

/// `N-TOOL-PIN` when `lunar.lock` does not pin lunar; a lock that does not
/// load is reported by the commands that need it.
fn tool_pin_note(lock: &Lock) -> Option<CheckProblem> {
    if lock.lunar.is_some() {
        return None;
    }
    Some(CheckProblem {
        file: Some(LOCK_FILE.to_string()),
        hint: Some("run `lunar lock --tool` with the lunar this project is built with".to_string()),
        next: vec!["lunar lock --tool".to_string()],
        ..CheckProblem::new(
            codes::N_TOOL_PIN,
            "lunar.lock does not pin lunar: any lunar runs this project with the defaults compiled into it".to_string(),
        )
    })
}

#[cfg(test)]
mod tests {
    fn fixture_project() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
    }

    use super::*;

    #[test]
    fn a_profile_finding_drops_the_code_and_level_it_was_formatted_with() {
        assert_eq!(
            finding_message("W-DEP warning a/config.toml: z"),
            "a/config.toml: z"
        );
        assert_eq!(
            finding_message("E-BOOT-TASK-AREA error profiles/p.toml no provider"),
            "profiles/p.toml no provider"
        );
        assert_eq!(finding_message("config.deprecated: old key"), "old key");
        assert_eq!(finding_message("an alias notice"), "an alias notice");
    }

    #[test]
    fn a_profile_error_keeps_its_other_lines_beside_the_binding_lines() {
        let direct = crate::build::direct_line(
            "boards/device/d/device.toml",
            Some(7),
            "profile p",
            "core/bound",
            "kp",
        );
        let other = "E-SRC error core/x/manifest.toml: source x does not exist".to_string();
        let err = |lines: Vec<String>| {
            anyhow::Error::new(
                ConfigError::many(
                    lines
                        .into_iter()
                        .map(|l| format!("profile p: {l}"))
                        .collect(),
                )
                .with_code("config.invalid"),
            )
        };
        let found = profile_error_problems(err(vec![direct.clone(), other.clone()]), "p");
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].code, codes::E_PLUGIN_DIRECT);
        assert_eq!(
            found[0].file.as_deref(),
            Some("boards/device/d/device.toml")
        );
        assert_eq!(found[0].line, Some(7));
        assert_eq!(found[1].code, "config.invalid");
        assert_eq!(found[1].file.as_deref(), Some("profiles/p.toml"));
        assert!(found[1].message.contains(&other), "{}", found[1].message);
        assert!(
            !found[1].message.contains("core/bound"),
            "{}",
            found[1].message
        );
        // Only binding lines: nothing else; none: the whole error.
        assert_eq!(profile_error_problems(err(vec![direct]), "p").len(), 1);
        let found = profile_error_problems(err(vec![other.clone()]), "p");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].code, "config.invalid");
    }

    fn problem(level: Level, code: &str) -> CheckProblem {
        CheckProblem {
            level,
            ..CheckProblem::new(code, String::new())
        }
    }

    #[test]
    fn errors_fail_and_warnings_pass_even_when_strict() {
        let mut result = section(Section::Vendor, "workdir");
        result.problems.push(problem(Level::Warning, "W-TOOL-PIN"));
        // A lint lowered to a warning.
        result
            .problems
            .push(problem(Level::Warning, codes::W_CORE_FFI));
        finish(&mut result, true);
        assert_eq!(result.status, Status::Pass);
        assert_eq!(result.warnings, 2);
        result.problems.push(problem(Level::Error, "E-REL"));
        finish(&mut result, false);
        assert_eq!(result.status, Status::Fail);
        let mut skipped = section(Section::Pins, "project");
        skipped.status = Status::Skipped;
        finish(&mut skipped, true);
        assert_eq!(skipped.status, Status::Skipped);
    }

    #[test]
    fn an_unavailable_index_section_does_not_fail_a_strict_run() {
        for (name, strict, status) in [
            (Section::Index, true, Status::Unavailable),
            (Section::Index, false, Status::Unavailable),
            (Section::Pins, true, Status::Fail),
        ] {
            let mut result = section(name, "locked");
            result.status = Status::Unavailable;
            finish(&mut result, strict);
            assert_eq!(result.status, status, "{name:?} strict {strict}");
        }
        // An error that it found still fails it.
        let mut result = section(Section::Index, "locked");
        result.status = Status::Unavailable;
        result
            .problems
            .push(problem(Level::Error, codes::E_VENDOR_INDEX));
        finish(&mut result, true);
        assert_eq!(result.status, Status::Fail);
    }

    #[test]
    fn a_missing_tool_makes_the_section_unavailable_not_failed() {
        let command = "sh scripts/fmt.sh --check";
        let text = "fmt.sh: missing tool: tombi (see STYLE.md)\n";
        let ScriptOutcome::Missing(tools, problems) =
            judge_script(Some(127), text, "build", command)
        else {
            panic!("exit 127 is a missing tool");
        };
        assert_eq!(tools, ["tombi"]);
        assert_eq!(problems[0].code, "tool.missing");
        assert_eq!(problems[0].level, Level::Warning);
        assert!(
            problems[0]
                .hint
                .as_deref()
                .unwrap()
                .contains("tombi==1.11.2")
        );
        // A shell's own 127 has no marker line and is still a missing tool.
        let shell = judge_script(Some(127), "sh: 1: cargo: not found\n", "build", command);
        assert!(matches!(shell, ScriptOutcome::Missing(..)));
        // Findings win over a missing tool: the section fails and still
        // names the tool.
        let ScriptOutcome::Fail(failed, missing) = judge_script(Some(3), text, "vendor", command)
        else {
            panic!("exit 3 is a failure");
        };
        assert_eq!(failed.code, codes::W_FMT);
        assert_eq!((failed.class, failed.level), (Class::Lint, Level::Error));
        assert_eq!(
            failed.hint.as_deref(),
            Some("run `sh scripts/fmt.sh` to fix what it reports")
        );
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].code, "tool.missing");
        // Any other status is a script that failed.
        let ScriptOutcome::Fail(failed, missing) =
            judge_script(Some(1), "boom\n", "vendor", command)
        else {
            panic!("exit 1 is a failure");
        };
        assert_eq!(
            (failed.code.as_str(), failed.level),
            ("check.script_failed", Level::Error)
        );
        assert!(missing.is_empty());
        assert!(matches!(
            judge_script(Some(0), "", "build", command),
            ScriptOutcome::Pass
        ));

        let mut result = section(Section::Format, "workdir");
        result.status = Status::Unavailable;
        result.problems = problems;
        finish(&mut result, false);
        assert_eq!(result.status, Status::Unavailable);
        assert_eq!(result.warnings, 1);
        // A strict run fails on a section that did not fully run.
        let mut strict = result.clone();
        finish(&mut strict, true);
        assert_eq!(strict.status, Status::Fail);
        // What the section did check still fails it.
        result
            .problems
            .push(problem(Level::Error, "check.script_failed"));
        finish(&mut result, false);
        assert_eq!(result.status, Status::Fail);
    }

    #[test]
    fn a_program_that_is_not_installed_is_a_missing_tool() {
        let outcome = run_script(
            Path::new("."),
            Path::new("lunar-no-such-program"),
            &["--check"],
            &[],
            "format",
            "lunar-no-such-program --check",
        )
        .unwrap();
        let ScriptOutcome::Missing(tools, problems) = outcome else {
            panic!("a program that is not found is a missing tool");
        };
        assert_eq!(tools, ["lunar-no-such-program"]);
        assert_eq!(problems[0].code, "tool.missing");
    }

    #[test]
    fn every_lint_fails_by_default_and_strict_or_not() {
        for info in crate::build::problem::CODE_TABLE {
            if info.class != Class::Lint {
                continue;
            }
            for strict in [false, true] {
                let mut result = section(Section::Vendor, "workdir");
                result
                    .problems
                    .push(CheckProblem::new(info.code, String::new()));
                finish(&mut result, strict);
                assert_eq!(result.status, Status::Fail, "{}", info.code);
            }
        }
    }

    /// The facts of every feature of `index`, from the toy plugin of the scan
    /// judgments' tests.
    fn toy_scan(root: &Path, _: &VendorIndex, ids: &[String]) -> Result<Scanned> {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        crate::kmi::scan::tests::toy(root, &ids)
    }

    /// [`rust_sources`] of the tree `root` indexed alone.
    fn sources_of(root: &Path, scan: &ScanFn<'_>) -> Vec<CheckProblem> {
        let index = VendorIndex::from_dir(root).unwrap();
        rust_sources(
            root,
            &index,
            crate::config::LUNAR_VENDOR,
            "2026-11-21".parse().unwrap(),
            scan,
        )
        .unwrap()
    }

    /// A vendor tree with the Rust features core/a and core/b, each with one
    /// unbudgeted unsafe site; core/a's build.toml does not parse.
    fn unscannable_tree(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lunar-check-all-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        crate::kmi::scan::tests::runtime_vendor(&root);
        for id in ["core/a", "core/b"] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("manifest.toml"), format!(
                "name = \"{id}\"\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n[preset]\nenable = true\n"
            )).unwrap();
            std::fs::write(dir.join("lib.rs"), "pub unsafe fn raw() {}\n").unwrap();
        }
        std::fs::write(root.join("core/a/build.toml"), "[rust\n").unwrap();
        root
    }

    #[test]
    fn an_answer_without_a_kind_of_fact_is_one_malformed_problem_of_its_feature() {
        let root = unscannable_tree("no-fact");
        std::fs::write(root.join("core/a/build.toml"), "").unwrap();
        std::fs::write(root.join("rust/lunar/lib.rs"), "pub fn f() {}\n").unwrap();
        // The provider's answer leaves out raw_sites, which no judgment of
        // the provider reads.
        let scan = |root: &Path, _: &VendorIndex, ids: &[String]| {
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            crate::kmi::scan::tests::toy_with(
                root,
                &ids,
                lunar_plugin_api::scan::ScanView::Full,
                &|_, result| {
                    for unit in &mut result.units {
                        if unit.id == "rust/lunar" {
                            unit.facts.raw_sites = None;
                        }
                    }
                },
            )
        };
        let problems = sources_of(&root, &scan);
        let of_provider: Vec<&CheckProblem> = problems
            .iter()
            .filter(|p| p.subject.as_deref() == Some("rust/lunar"))
            .collect();
        assert_eq!(of_provider.len(), 1, "{problems:?}");
        assert_eq!(of_provider[0].code, "E-RUST");
        assert_eq!(
            of_provider[0].message,
            "plugin lunar-rust (vendor:lunar): scan on rust/lunar: malformed: fact raw_sites: the plugin did not answer it"
        );
        // The other features are judged as before.
        assert!(
            problems
                .iter()
                .any(|p| p.subject.as_deref() == Some("core/b") && p.code == "E-BUDGET"),
            "{problems:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_feature_that_cannot_be_scanned_does_not_hide_the_others() {
        let root = unscannable_tree("scan");
        let problems = sources_of(&root, &toy_scan);
        let found: Vec<(&str, &str)> = problems
            .iter()
            .map(|p| (p.subject.as_deref().unwrap(), p.code.as_str()))
            .collect();
        // The parse error keeps its own code.
        assert_eq!(
            found,
            [("core/a", "E-PARSE"), ("core/b", "E-BUDGET")],
            "{problems:?}"
        );
        assert!(problems[0].message.contains("build.toml"), "{problems:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_toml_that_does_not_parse_is_reported_once() {
        let root = unscannable_tree("parse");
        let project = Project::load(&fixture_project()).unwrap();
        let result = vendor_section_with(
            &project,
            &Home::new(root.join("home")),
            Some(&root),
            "2026-11-21".parse().unwrap(),
            &toy_scan,
        );
        let parse: Vec<&CheckProblem> = result
            .problems
            .iter()
            .filter(|p| p.subject.as_deref() == Some("core/a") && p.code == codes::E_PARSE)
            .collect();
        assert_eq!(parse.len(), 1, "{:?}", result.problems);
        assert!(
            !result.problems.iter().any(|p| p.code == codes::E_RUST),
            "{:?}",
            result.problems
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_provider_that_still_declares_rust_markers_is_e_prov() {
        let root = unscannable_tree("markers");
        std::fs::remove_file(root.join("core/a/build.toml")).unwrap();
        std::fs::write(
            root.join("rust/lunar/manifest.toml"),
            format!(
                "{}[provides]\nrust_markers = {{ protocol = 1 }}\n",
                crate::kmi::scan::tests::FEATURE
            ),
        )
        .unwrap();
        let project = Project::load(&fixture_project()).unwrap();
        let result = vendor_section_with(
            &project,
            &Home::new(root.join("home")),
            Some(&root),
            "2026-11-21".parse().unwrap(),
            &toy_scan,
        );
        let found: Vec<(Option<&str>, &str)> = result
            .problems
            .iter()
            .filter(|p| p.code == codes::E_PROV)
            .map(|p| (p.subject.as_deref(), p.message.as_str()))
            .collect();
        assert!(
            found
                .iter()
                .any(|(subject, message)| *subject == Some("rust/lunar")
                    && message.contains("rust_markers is no longer read: declare rust_runtime")),
            "{found:?}"
        );
        for id in ["core/a", "core/b"] {
            assert!(
                found.iter().any(|(subject, message)| *subject == Some(id)
                    && message.contains("no feature provides rust_runtime")),
                "{id}: {found:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn section_names_round_trip() {
        for section in Section::ALL {
            assert_eq!(Section::parse(section.as_str()), Some(section));
            assert_eq!(serde_json::to_value(section).unwrap(), section.as_str());
        }
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
    }
}
