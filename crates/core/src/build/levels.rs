// SPDX-License-Identifier: Apache-2.0
//! The level of a finding: the class of its code ([`CODE_TABLE`]) and the
//! adjustments of `--warn` and `--allow`, `LUNAR_WARN` and `LUNAR_ALLOW`, and
//! `[lints]` in lunar.toml, in that order of precedence
//! (`docs/en/spec/errors.md`).
//!
//! - An `error` is always an error.
//! - A `lint` is an error by default; it can be lowered to a warning
//!   (`warn`) or hidden (`allow`), except with `--strict` or under CI (`CI`
//!   set to anything but empty, `0` or `false`), where every lint is an
//!   error whatever the adjustments say.
//! - A `warning` stays a warning; `[lints]` can raise it to an error.
//! - A `note` can be hidden, or raised to a warning or an error.
//!
//! The command line sets the adjustments once, before a command runs
//! ([`set`]); a problem takes its level when it is made, so every check
//! that asks [`crate::build::problem::Problem::is_error`] sees the adjusted
//! level. Without [`set`] (tests, library use) every code has the level of
//! its class.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::build::problem::{CODE_TABLE, Class, Level, class_of};

/// The group name of every lint.
pub const LINTS: &str = "lints";
/// The group name of every note.
pub const NOTES: &str = "notes";

/// What an adjustment does to the codes it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Setting {
    /// Hide.
    Allow,
    /// Report as a warning.
    Warn,
    /// Report as an error.
    Deny,
}

impl Setting {
    pub fn as_str(self) -> &'static str {
        match self {
            Setting::Allow => "allow",
            Setting::Warn => "warn",
            Setting::Deny => "deny",
        }
    }
}

/// Where an adjustment comes from, in order of precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// `--warn` and `--allow`.
    Cli,
    /// `LUNAR_WARN` and `LUNAR_ALLOW`.
    Env,
    /// `[lints]` in lunar.toml.
    Project,
}

impl Source {
    /// How the end of a report names it.
    pub fn describe(self) -> &'static str {
        match self {
            Source::Cli => "--warn/--allow",
            Source::Env => "LUNAR_WARN/LUNAR_ALLOW",
            Source::Project => "lunar.toml [lints]",
        }
    }
}

/// The adjustments of one source: by code, and for the `lints` and `notes`
/// groups. A code's own entry wins over its group's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Rules {
    codes: BTreeMap<String, Setting>,
    lints: Option<Setting>,
    notes: Option<Setting>,
}

impl Rules {
    fn get(&self, code: &str, class: Class) -> Option<Setting> {
        if let Some(setting) = self.codes.get(code) {
            return Some(*setting);
        }
        match class {
            Class::Lint => self.lints,
            Class::Note => self.notes,
            Class::Error | Class::Warning => None,
        }
    }

    fn is_empty(&self) -> bool {
        self.codes.is_empty() && self.lints.is_none() && self.notes.is_none()
    }

    /// Whether some entry would lower or hide a lint.
    fn lowers_a_lint(&self) -> bool {
        self.lints.is_some_and(|s| s != Setting::Deny)
            || self
                .codes
                .iter()
                .any(|(code, s)| class_of(code) == Some(Class::Lint) && *s != Setting::Deny)
    }
}

/// The level of one code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The class of the code; a code outside the table is a warning.
    pub class: Class,
    /// `None` when the code is hidden.
    pub level: Option<Level>,
    /// The source that lowered a lint to a warning.
    pub downgraded: Option<Source>,
}

/// Every adjustment that applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Levels {
    strict: bool,
    cli: Rules,
    env: Rules,
    project: Rules,
}

/// Why an adjustment is refused: the target and the reason, for
/// `cli.usage` (command line, environment) or `config.invalid` (lunar.toml).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub target: String,
    pub reason: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.target, self.reason)
    }
}

/// Where an adjustment is written, for the rules of [`check_target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// `--warn`, `LUNAR_WARN`.
    Warn,
    /// `--allow`, `LUNAR_ALLOW`.
    Allow,
    /// A key of `[lints]` with its value.
    Project(Setting),
}

/// Checks one target of an adjustment.
fn check_target(target: &str, place: Place) -> Result<(), Refused> {
    let refused = |reason: String| {
        Err(Refused {
            target: target.to_string(),
            reason,
        })
    };
    match target {
        LINTS => return Ok(()),
        NOTES => {
            return match place {
                Place::Warn => refused(
                    "--warn takes a code or lints; raise the notes with [lints] in lunar.toml"
                        .to_string(),
                ),
                Place::Allow | Place::Project(_) => Ok(()),
            };
        }
        _ => {}
    }
    match class_of(target) {
        None => refused(format!(
            "not a code of a finding; the codes and their classes are in docs/en/spec/errors.md (`lunar explain <code> --kind code`), and the groups are {LINTS} and {NOTES}"
        )),
        Some(Class::Error) => refused(
            "an error, which is always reported as one; only lints and notes can be lowered or hidden, and warnings and notes raised".to_string(),
        ),
        Some(Class::Warning) => match place {
            Place::Allow | Place::Project(Setting::Allow) => refused(
                "a warning, which is always reported; it can only be raised (deny in [lints])"
                    .to_string(),
            ),
            _ => Ok(()),
        },
        Some(Class::Lint | Class::Note) => Ok(()),
    }
}

/// The comma-separated targets of an environment variable.
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `value`, the value of `CI`, means a CI run: anything but empty,
/// `0` and `false`.
pub fn ci_value(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| {
        !v.is_empty() && v != "0" && !v.to_str().is_some_and(|v| v.eq_ignore_ascii_case("false"))
    })
}

fn rules_of(warn: &[String], allow: &[String]) -> Result<Rules, Refused> {
    let mut rules = Rules::default();
    // --allow wins over --warn for the same target: the order of two flags
    // is not something to read meaning from.
    for (targets, setting, place) in [
        (warn, Setting::Warn, Place::Warn),
        (allow, Setting::Allow, Place::Allow),
    ] {
        for target in targets {
            check_target(target, place)?;
            match target.as_str() {
                LINTS => rules.lints = Some(setting),
                NOTES => rules.notes = Some(setting),
                code => {
                    rules.codes.insert(code.to_string(), setting);
                }
            }
        }
    }
    Ok(rules)
}

impl Levels {
    /// `strict`: `--strict`, or a CI run ([`ci_value`]).
    pub fn new(strict: bool) -> Self {
        Self {
            strict,
            ..Self::default()
        }
    }

    pub fn strict(&self) -> bool {
        self.strict
    }

    /// The same adjustments with `--strict` on (`lunar check --all --strict`).
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict |= strict;
        self
    }

    /// `--warn` and `--allow`.
    pub fn with_cli(mut self, warn: &[String], allow: &[String]) -> Result<Self, Refused> {
        self.cli = rules_of(warn, allow)?;
        Ok(self)
    }

    /// `LUNAR_WARN` and `LUNAR_ALLOW`, each a comma-separated list.
    pub fn with_env(mut self, warn: Option<&str>, allow: Option<&str>) -> Result<Self, Refused> {
        self.env = rules_of(
            &warn.map(split_list).unwrap_or_default(),
            &allow.map(split_list).unwrap_or_default(),
        )?;
        Ok(self)
    }

    /// `[lints]` of lunar.toml.
    pub fn with_project(mut self, lints: &BTreeMap<String, Setting>) -> Result<Self, Refused> {
        self.project = project_rules(lints)?;
        Ok(self)
    }

    /// Whether `--strict` or CI ignores adjustments that lower or hide a
    /// lint, so that a command can say so once.
    pub fn ignores_lowered_lints(&self) -> bool {
        self.strict
            && (self.cli.lowers_a_lint()
                || self.env.lowers_a_lint()
                || self.project.lowers_a_lint())
    }

    /// Whether any adjustment is given at all.
    pub fn is_default(&self) -> bool {
        self.cli.is_empty() && self.env.is_empty() && self.project.is_empty()
    }

    /// The level of `code`.
    pub fn verdict(&self, code: &str) -> Verdict {
        let Some(class) = class_of(code) else {
            return Verdict {
                class: Class::Warning,
                level: Some(Level::Warning),
                downgraded: None,
            };
        };
        let mut verdict = Verdict {
            class,
            level: Some(class.default_level()),
            downgraded: None,
        };
        if class == Class::Error {
            return verdict;
        }
        let found = [
            (Source::Cli, &self.cli),
            (Source::Env, &self.env),
            (Source::Project, &self.project),
        ]
        .into_iter()
        .find_map(|(source, rules)| rules.get(code, class).map(|s| (source, s)));
        let Some((source, setting)) = found else {
            return verdict;
        };
        match (class, setting) {
            // --strict and CI keep every lint an error.
            (Class::Lint, _) if self.strict => {}
            (Class::Lint, Setting::Warn) => {
                verdict.level = Some(Level::Warning);
                verdict.downgraded = Some(source);
            }
            (Class::Lint | Class::Note, Setting::Allow) => verdict.level = None,
            (Class::Note, Setting::Warn) => verdict.level = Some(Level::Warning),
            (Class::Note | Class::Warning, Setting::Deny) => verdict.level = Some(Level::Error),
            // A lint's deny is its default, a warning's warn too; a warning's
            // allow is refused when the adjustments are read.
            _ => {}
        }
        verdict
    }
}

/// `[lints]`: a key is a code or `lints`/`notes`, its value `allow`, `warn`
/// or `deny`.
fn project_rules(lints: &BTreeMap<String, Setting>) -> Result<Rules, Refused> {
    let mut rules = Rules::default();
    for (target, setting) in lints {
        check_target(target, Place::Project(*setting))?;
        match target.as_str() {
            LINTS => rules.lints = Some(*setting),
            NOTES => rules.notes = Some(*setting),
            code => {
                rules.codes.insert(code.to_string(), *setting);
            }
        }
    }
    Ok(rules)
}

/// Checks `[lints]` of lunar.toml: the first refused entry.
pub fn check_project(lints: &BTreeMap<String, Setting>) -> Result<(), Refused> {
    project_rules(lints).map(|_| ())
}

static CURRENT: RwLock<Option<Arc<Levels>>> = RwLock::new(None);

thread_local! {
    /// The adjustments of [`scoped`] on this thread, which win over [`set`].
    static SCOPED: std::cell::RefCell<Option<Arc<Levels>>> = const { std::cell::RefCell::new(None) };
}

/// Sets the adjustments of this run; the command line calls it once the
/// project is loaded, before anything reports.
pub fn set(levels: Levels) {
    if let Ok(mut current) = CURRENT.write() {
        *current = Some(Arc::new(levels));
    }
}

/// Runs `f` with `levels` as the adjustments of this thread, whatever
/// [`set`] says, and restores the previous ones afterwards (also when `f`
/// panics). For callers that run checks of several configurations in one
/// process, such as tests that run in parallel threads.
pub fn scoped<R>(levels: Levels, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Arc<Levels>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            SCOPED.with(|s| *s.borrow_mut() = previous);
        }
    }
    let _restore = Restore(SCOPED.with(|s| s.borrow_mut().replace(Arc::new(levels))));
    f()
}

/// The adjustments of this run; every code at its class's level when none
/// were set.
pub fn current() -> Arc<Levels> {
    if let Some(levels) = SCOPED.with(|s| s.borrow().clone()) {
        return levels;
    }
    CURRENT
        .read()
        .ok()
        .and_then(|c| c.clone())
        .unwrap_or_default()
}

/// The level of `code` in this run.
pub fn verdict(code: &str) -> Verdict {
    current().verdict(code)
}

/// Whether `code` is hidden in this run.
pub fn hidden(code: &str) -> bool {
    verdict(code).level.is_none()
}

/// The code a formatted finding starts with (`<code> ...` or `<code>:
/// ...`), when it is one of the table.
pub fn line_code(line: &str) -> Option<&str> {
    let first = line.split_whitespace().next()?.trim_end_matches(':');
    class_of(first).map(|_| first)
}

/// Removes the formatted findings whose code is hidden in this run from
/// `lines` and adds them to `suppressed` (code → count).
pub fn retain_lines(lines: &mut Vec<String>, suppressed: &mut BTreeMap<String, usize>) {
    lines.retain(|line| match line_code(line) {
        Some(code) if hidden(code) => {
            *suppressed.entry(code.to_string()).or_default() += 1;
            false
        }
        _ => true,
    });
}

/// Adds `more` to `suppressed`.
pub fn add_suppressed(suppressed: &mut BTreeMap<String, usize>, more: &BTreeMap<String, usize>) {
    for (code, count) in more {
        *suppressed.entry(code.clone()).or_default() += count;
    }
}

/// Whether a formatted finding is shown in this run: every line but one
/// whose code is hidden.
pub fn shown(line: &str) -> bool {
    !line_code(line).is_some_and(hidden)
}

/// Reports a formatted finding on stderr while lunar works, unless it is
/// hidden: a line with a code as a finding, any other as a warning.
pub fn report(line: &str) {
    if !shown(line) {
        return;
    }
    let mut fields = line.split_whitespace();
    let leveled = fields.next().is_some_and(|code| class_of(code).is_some())
        && matches!(fields.next(), Some("error" | "warning" | "note"));
    if leveled {
        crate::infra::progress::finding(line);
    } else {
        crate::infra::progress::warn(line);
    }
}

/// [`summary_lines`] for formatted findings (`<code> <level> ...`): a line
/// at warning level whose code a source lowered counts as lowered.
pub fn summary_of_lines(lines: &[String], suppressed: &BTreeMap<String, usize>) -> Vec<String> {
    summary_lines(
        lines
            .iter()
            .filter(|line| crate::build::problem::diagnostic_level(line) == Level::Warning)
            .filter_map(|line| line_code(line)),
        suppressed,
    )
}

/// The lines that end a report of findings: how many lints each source of
/// adjustments lowered to warnings (`downgraded`: the codes of the lowered
/// findings that the report lists), and how many findings of which codes
/// the adjustments hid (`suppressed`).
pub fn summary_lines<'a>(
    downgraded: impl IntoIterator<Item = &'a str>,
    suppressed: &BTreeMap<String, usize>,
) -> Vec<String> {
    let mut by_source: BTreeMap<Source, usize> = BTreeMap::new();
    for code in downgraded {
        if let Some(source) = verdict(code).downgraded {
            *by_source.entry(source).or_default() += 1;
        }
    }
    let mut lines: Vec<String> = by_source
        .into_iter()
        .map(|(source, n)| format!("{n} lint(s) lowered to warnings by {}", source.describe()))
        .collect();
    if !suppressed.is_empty() {
        let total: usize = suppressed.values().sum();
        let codes: Vec<String> = suppressed
            .iter()
            .map(|(code, n)| format!("{code} ({n})"))
            .collect();
        lines.push(format!(
            "{total} finding(s) hidden by --allow, LUNAR_ALLOW or lunar.toml [lints]: {}",
            codes.join(", ")
        ));
    }
    lines
}

/// The codes of every class, for `lunar explain <code> --kind code`.
pub fn table() -> &'static [crate::build::problem::CodeInfo] {
    CODE_TABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classes_give_the_default_levels() {
        let levels = Levels::default();
        assert_eq!(levels.verdict("E-REL").level, Some(Level::Error));
        assert_eq!(levels.verdict("W-DEP").level, Some(Level::Error));
        assert_eq!(levels.verdict("W-TOOL-PIN").level, Some(Level::Warning));
        assert_eq!(levels.verdict("N-UNCHECKED").level, Some(Level::Note));
        // A code outside the table, such as an alias notice, is a warning.
        let other = levels.verdict("not-a-code");
        assert_eq!(
            (other.class, other.level),
            (Class::Warning, Some(Level::Warning))
        );
    }

    #[test]
    fn errors_cannot_be_lowered_and_warnings_not_hidden() {
        for (warn, allow) in [
            (&["E-REL"][..], &[][..]),
            (&[], &["E-REL"]),
            (&[], &["trust.unconfirmed"]),
        ] {
            let refused = Levels::default()
                .with_cli(&strings(warn), &strings(allow))
                .unwrap_err();
            assert!(!refused.reason.is_empty(), "{refused}");
        }
        assert!(
            Levels::default()
                .with_cli(&[], &strings(&["W-TOOL-PIN"]))
                .is_err()
        );
        assert!(
            Levels::default()
                .with_cli(&strings(&["notes"]), &[])
                .is_err()
        );
        assert!(
            Levels::default()
                .with_env(Some("W-DEP, lints"), Some("notes,N-STOCK"))
                .is_ok()
        );
        assert!(Levels::default().with_env(Some("E-PARSE"), None).is_err());
        let mut lints = BTreeMap::new();
        lints.insert("E-LIC".to_string(), Setting::Warn);
        assert!(check_project(&lints).is_err());
        lints.clear();
        lints.insert("W-TOOL-PIN".to_string(), Setting::Allow);
        assert!(check_project(&lints).is_err());
        lints.insert("W-TOOL-PIN".to_string(), Setting::Deny);
        assert!(check_project(&lints).is_ok());
        lints.insert("X-NOPE".to_string(), Setting::Deny);
        assert!(check_project(&lints).is_err());
    }

    #[test]
    fn the_command_line_wins_over_the_environment_and_the_project() {
        let mut lints = BTreeMap::new();
        lints.insert("W-DEP".to_string(), Setting::Allow);
        lints.insert("lints".to_string(), Setting::Warn);
        lints.insert("N-STOCK".to_string(), Setting::Deny);
        lints.insert("W-TOOL-PIN".to_string(), Setting::Deny);
        let project = Levels::default().with_project(&lints).unwrap();
        assert_eq!(project.verdict("W-DEP").level, None);
        let desc = project.verdict("W-DESC");
        assert_eq!(desc.level, Some(Level::Warning));
        assert_eq!(desc.downgraded, Some(Source::Project));
        assert_eq!(project.verdict("N-STOCK").level, Some(Level::Error));
        assert_eq!(project.verdict("W-TOOL-PIN").level, Some(Level::Error));
        let env = project.clone().with_env(Some("W-DEP"), None).unwrap();
        let dep = env.verdict("W-DEP");
        assert_eq!(
            (dep.level, dep.downgraded),
            (Some(Level::Warning), Some(Source::Env))
        );
        let cli = env.with_cli(&[], &strings(&["W-DEP"])).unwrap();
        assert_eq!(cli.verdict("W-DEP").level, None);
        // A code's own entry wins over its group in one source.
        let both = Levels::default()
            .with_cli(&strings(&["lints"]), &strings(&["W-OFF"]))
            .unwrap();
        assert_eq!(both.verdict("W-OFF").level, None);
        assert_eq!(both.verdict("W-SRC").level, Some(Level::Warning));
        // --allow wins over --warn for one target.
        let one = Levels::default()
            .with_cli(&strings(&["W-OFF"]), &strings(&["W-OFF"]))
            .unwrap();
        assert_eq!(one.verdict("W-OFF").level, None);
    }

    #[test]
    fn strict_keeps_every_lint_an_error_and_says_so() {
        let mut lints = BTreeMap::new();
        lints.insert("lints".to_string(), Setting::Allow);
        lints.insert("N-STOCK".to_string(), Setting::Warn);
        let levels = Levels::default()
            .with_project(&lints)
            .unwrap()
            .with_cli(&strings(&["W-DEP"]), &strings(&["notes"]))
            .unwrap();
        assert!(!levels.ignores_lowered_lints());
        let strict = levels.with_strict(true);
        assert!(strict.ignores_lowered_lints());
        let dep = strict.verdict("W-DEP");
        assert_eq!((dep.level, dep.downgraded), (Some(Level::Error), None));
        assert_eq!(strict.verdict("W-SRC").level, Some(Level::Error));
        // Notes are no lints: hiding and raising them still apply.
        assert_eq!(strict.verdict("N-UNCHECKED").level, None);
        assert!(!Levels::new(true).ignores_lowered_lints());
    }

    #[test]
    fn ci_counts_unless_empty_zero_or_false() {
        let ci = |v: &str| ci_value(Some(std::ffi::OsStr::new(v)));
        assert!(ci("true"));
        assert!(ci("1"));
        // Not empty: a space is a value too.
        assert!(ci(" "));
        assert!(!ci(""));
        assert!(!ci("0"));
        assert!(!ci("FALSE"));
        assert!(!ci_value(None));
    }

    #[test]
    fn scoped_adjustments_apply_to_this_thread_only_and_are_restored() {
        let lowered = Levels::default()
            .with_cli(&strings(&["W-OFF"]), &strings(&["N-STOCK"]))
            .unwrap();
        let inner = scoped(lowered, || {
            let other = std::thread::spawn(|| verdict("W-OFF").level)
                .join()
                .unwrap();
            (verdict("W-OFF").level, hidden("N-STOCK"), other)
        });
        assert_eq!(inner, (Some(Level::Warning), true, Some(Level::Error)));
        assert_eq!(verdict("W-OFF").level, Some(Level::Error));
        let caught = std::panic::catch_unwind(|| {
            scoped(Levels::new(true), || panic!("inside"));
        });
        assert!(caught.is_err());
        assert!(SCOPED.with(|s| s.borrow().is_none()));
    }

    #[test]
    fn lines_of_a_hidden_code_are_counted_out() {
        // Without set(), nothing is hidden.
        let mut lines = strings(&["N-UNCHECKED note x y", "an alias notice"]);
        let mut suppressed = BTreeMap::new();
        retain_lines(&mut lines, &mut suppressed);
        assert_eq!(lines.len(), 2);
        assert!(suppressed.is_empty());
        assert_eq!(
            line_code("E-BOOT-CMDLINE warning x: y"),
            Some("E-BOOT-CMDLINE")
        );
        assert_eq!(
            line_code("config.deprecated: profiles/p.toml: z"),
            Some("config.deprecated")
        );
        assert_eq!(line_code("profiles/p.toml: feature a"), None);
    }

    #[test]
    fn hidden_lines_leave_the_reports_and_lowered_ones_are_counted() {
        let levels = Levels::new(false)
            .with_cli(&["W-DEP".to_string()], &["notes".to_string()])
            .unwrap();
        scoped(levels, || {
            let mut lines = strings(&[
                "N-UNCHECKED note x: y",
                "W-DEP warning a/config.toml: z",
                "E-BIND error modules/m.ko: w",
                "an alias notice",
            ]);
            let mut suppressed = BTreeMap::new();
            retain_lines(&mut lines, &mut suppressed);
            assert_eq!(
                lines,
                [
                    "W-DEP warning a/config.toml: z",
                    "E-BIND error modules/m.ko: w",
                    "an alias notice"
                ]
            );
            assert_eq!(suppressed, BTreeMap::from([("N-UNCHECKED".to_string(), 1)]));
            assert!(!shown("N-UNCHECKED note x: y"));
            assert!(shown("an alias notice"));
            let ((), reported) = crate::infra::progress::capture(|| {
                report("N-STOCK note a: b");
                report("E-BIND error modules/m.ko: w");
                report("an alias notice");
            });
            assert_eq!(
                reported,
                ["E-BIND error modules/m.ko: w", "warning: an alias notice"]
            );
            assert_eq!(
                summary_of_lines(&lines, &suppressed),
                [
                    "1 lint(s) lowered to warnings by --warn/--allow",
                    "1 finding(s) hidden by --allow, LUNAR_ALLOW or lunar.toml [lints]: N-UNCHECKED (1)"
                ]
            );
        });
    }
}
