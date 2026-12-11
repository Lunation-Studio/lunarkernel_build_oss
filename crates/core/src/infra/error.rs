// SPDX-License-Identifier: Apache-2.0
use std::ffi::OsStr;
use std::fmt;
use std::sync::{Arc, OnceLock};

use thiserror::Error;

use super::report::{EXIT_CONFIG, EXIT_FAILURE};

/// Guidance attached to an error without changing its message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorDetails {
    pub code: Option<&'static str>,
    /// `at` and `why`, boxed to keep the error types small.
    pub place: Option<Box<Place>>,
    pub hint: Option<String>,
    pub next: Vec<String>,
    pub exit_code: Option<u8>,
}

/// Where a problem is and why it is one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    /// A file (with its line when known) and the key, or a feature ID. Built
    /// with [`location`].
    pub at: Option<String>,
    /// The rule that the input breaks.
    pub why: Option<String>,
}

/// The `at` of an error: `<file>[:<line>]`, then `: <key>` when a key or
/// feature ID narrows it down.
pub fn location(file: impl fmt::Display, line: Option<usize>, key: Option<&str>) -> String {
    let mut out = file.to_string();
    if let Some(line) = line {
        out.push_str(&format!(":{line}"));
    }
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        if out.is_empty() {
            out.push_str(key);
        } else {
            out.push_str(&format!(": {key}"));
        }
    }
    out
}

impl ErrorDetails {
    pub fn new(code: &'static str) -> Self {
        Self {
            code: Some(code),
            ..Self::default()
        }
    }

    pub fn at(mut self, at: impl Into<String>) -> Self {
        self.place.get_or_insert_default().at = Some(at.into());
        self
    }

    pub fn why(mut self, why: impl Into<String>) -> Self {
        self.place.get_or_insert_default().why = Some(why.into());
        self
    }

    /// The `at` given with [`ErrorDetails::at`].
    pub fn at_ref(&self) -> Option<&String> {
        self.place.as_ref()?.at.as_ref()
    }

    /// The `why` given with [`ErrorDetails::why`].
    pub fn why_ref(&self) -> Option<&String> {
        self.place.as_ref()?.why.as_ref()
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn next(mut self, command: impl Into<String>) -> Self {
        self.next.push(command.into());
        self
    }

    pub fn exit_code(mut self, exit_code: u8) -> Self {
        self.exit_code = Some(exit_code);
        self
    }
}

#[derive(Debug)]
pub struct CodedError {
    inner: anyhow::Error,
    pub details: ErrorDetails,
}

impl fmt::Display for CodedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner: &(dyn std::error::Error + 'static) = self.inner.as_ref();
        fmt::Display::fmt(inner, f)
    }
}

impl std::error::Error for CodedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // Display already renders the inner error's first layer. Skip that
        // layer here so anyhow's alternate display does not repeat it.
        self.inner.source()
    }
}

/// An error that several holders keep: it displays as the error it wraps
/// and reports its code, place and guidance ([`error_report`]).
#[derive(Debug, Clone)]
pub struct SharedError {
    inner: Arc<anyhow::Error>,
}

impl SharedError {
    pub fn new(err: anyhow::Error) -> SharedError {
        SharedError {
            inner: Arc::new(err),
        }
    }

    /// The first layer of the wrapped error.
    fn first(&self) -> &(dyn std::error::Error + 'static) {
        self.inner.as_ref().as_ref()
    }
}

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.first(), f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // As for CodedError: Display renders the first layer already.
        self.inner.source()
    }
}

pub trait ErrorExt {
    fn coded(self, details: ErrorDetails) -> anyhow::Error;

    /// Attach a code only when the error would otherwise report `runtime.failed`.
    fn default_code(self, details: ErrorDetails) -> anyhow::Error;
}

impl ErrorExt for anyhow::Error {
    fn coded(self, details: ErrorDetails) -> anyhow::Error {
        CodedError {
            inner: self,
            details,
        }
        .into()
    }

    fn default_code(self, details: ErrorDetails) -> anyhow::Error {
        if error_report(&self).code == "runtime.failed" {
            self.coded(details)
        } else {
            self
        }
    }
}

pub trait ResultExt<T> {
    fn coded(self, details: ErrorDetails) -> anyhow::Result<T>;
    fn default_code(self, details: ErrorDetails) -> anyhow::Result<T>;
}

impl<T, E: Into<anyhow::Error>> ResultExt<T> for Result<T, E> {
    fn coded(self, details: ErrorDetails) -> anyhow::Result<T> {
        self.map_err(|err| err.into().coded(details))
    }

    fn default_code(self, details: ErrorDetails) -> anyhow::Result<T> {
        self.map_err(|err| err.into().default_code(details))
    }
}

/// Resolved error metadata for the CLI's external error contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorReport {
    pub code: &'static str,
    pub at: Option<String>,
    pub why: Option<String>,
    pub hint: Option<String>,
    pub next: Vec<String>,
    pub exit_code: u8,
}

/// The code that a layer of `err` names itself, without the fallbacks of
/// [`error_report`].
pub fn explicit_code(err: &anyhow::Error) -> Option<&'static str> {
    let mut cause: &(dyn std::error::Error + 'static) = err.as_ref();
    loop {
        if let Some(shared) = cause.downcast_ref::<SharedError>() {
            cause = shared.first();
            continue;
        }
        if let Some(coded) = cause.downcast_ref::<CodedError>() {
            if coded.details.code.is_some() {
                return coded.details.code;
            }
            cause = coded.inner.as_ref();
            continue;
        }
        if let Some(code) = cause
            .downcast_ref::<ConfigError>()
            .and_then(|err| err.details.code)
        {
            return Some(code);
        }
        cause = cause.source()?;
    }
}

pub fn error_report(err: &anyhow::Error) -> ErrorReport {
    let mut explicit = None;
    let mut config = None;
    let mut fetch = None;
    // `at`, `why` and `hint` of the outermost layer that gives them, for an
    // explicit layer without them: an outer layer often adds a code to an
    // error whose inner layer knows the place and the fix.
    let mut at = None;
    let mut why = None;
    let mut hint = None;
    let mut cause: &(dyn std::error::Error + 'static) = err.as_ref();
    loop {
        // The wrapped first layer is a layer of the chain too.
        if let Some(shared) = cause.downcast_ref::<SharedError>() {
            cause = shared.first();
            continue;
        }
        let details = cause
            .downcast_ref::<CodedError>()
            .map(|coded| &coded.details)
            .or_else(|| cause.downcast_ref::<ConfigError>().map(|err| &err.details));
        if let Some(details) = details {
            at = at.or(details.at_ref());
            why = why.or(details.why_ref());
            hint = hint.or(details.hint.as_ref());
        }
        if let Some(coded) = cause.downcast_ref::<CodedError>() {
            if explicit.is_none() && coded.details.code.is_some() {
                explicit = Some(&coded.details);
            }
            // Inspect the wrapped first layer too: source() skips it only
            // to keep the displayed chain unchanged.
            cause = coded.inner.as_ref();
            continue;
        }
        if let Some(err) = cause.downcast_ref::<ConfigError>() {
            config.get_or_insert(&err.details);
            if explicit.is_none() && err.details.code.is_some() {
                explicit = Some(&err.details);
            }
        }
        if let Some(err) = cause.downcast_ref::<FetchError>() {
            fetch.get_or_insert(match err {
                FetchError::NotFound { .. } => "network.not_found",
                FetchError::Unreachable { .. } => "network.unreachable",
            });
        }
        match cause.source() {
            Some(source) => cause = source,
            None => break,
        }
    }
    let fallback = if config.is_some() {
        "config.invalid"
    } else {
        fetch.unwrap_or("runtime.failed")
    };
    let details = explicit.or(config).cloned().unwrap_or_default();
    ErrorReport {
        code: details.code.unwrap_or(fallback),
        at: details.at_ref().or(at).cloned(),
        why: details.why_ref().or(why).cloned(),
        hint: details.hint.or_else(|| hint.cloned()),
        next: details.next,
        exit_code: details.exit_code.unwrap_or(if config.is_some() {
            EXIT_CONFIG
        } else {
            EXIT_FAILURE
        }),
    }
}

/// The command line of this run and the global options that choose its
/// project, home, runner and toolchain, as [`set_invocation`] recorded them.
struct Invocation {
    command: String,
    options: Vec<String>,
}

static INVOCATION: OnceLock<Invocation> = OnceLock::new();

/// Records the command line of this run (`args` as `std::env::args_os`
/// gives them) and the global options that choose the project, home,
/// runner and toolchain (`options`, such as `--home <dir>`) once at
/// start-up, so that an error can name commands that work on the same
/// inputs. Arguments that are not UTF-8 leave it unrecorded; later calls
/// are ignored.
pub fn set_invocation<S: AsRef<OsStr>>(args: &[S], options: &[S]) {
    let utf8 = |words: &[S], skip: usize| -> Option<Vec<String>> {
        words
            .iter()
            .skip(skip)
            .map(|word| word.as_ref().to_str().map(str::to_string))
            .collect()
    };
    if let (Some(words), Some(options)) = (utf8(args, 1), utf8(options, 0)) {
        let argv: Vec<String> = std::iter::once("lunar".to_string()).chain(words).collect();
        let _ = INVOCATION.set(Invocation {
            command: super::progress::shell_words(&argv),
            options,
        });
    }
}

/// The command line of this run as [`set_invocation`] recorded it, quoted
/// for a shell; `fallback` when nothing recorded it (the library alone,
/// unit tests).
pub fn invocation_or(fallback: impl FnOnce() -> String) -> String {
    INVOCATION
        .get()
        .map(|invocation| invocation.command.clone())
        .unwrap_or_else(fallback)
}

/// `lunar <words>` with this run's global options for the project, home,
/// runner and toolchain, quoted for a shell.
pub fn lunar_command<S: AsRef<str>>(words: &[S]) -> String {
    let argv: Vec<String> = std::iter::once("lunar".to_string())
        .chain(words.iter().map(|word| word.as_ref().to_string()))
        .chain(
            INVOCATION
                .get()
                .into_iter()
                .flat_map(|i| i.options.iter().cloned()),
        )
        .collect();
    super::progress::shell_words(&argv)
}

pub fn error_document(err: &anyhow::Error, report: &ErrorReport) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "error": {
            "code": report.code,
            "message": format!("{err:#}"),
            "at": report.at,
            "why": report.why,
            "hint": report.hint,
            "next": report.next,
            "exit_code": report.exit_code,
        }
    })
}

#[derive(Debug, Clone, Error)]
#[error("{}", render(.problems))]
pub struct ConfigError {
    pub problems: Vec<String>,
    pub details: ErrorDetails,
}

impl ConfigError {
    pub fn new(problem: impl Into<String>) -> Self {
        Self {
            problems: vec![problem.into()],
            details: ErrorDetails::default(),
        }
    }

    pub fn many(problems: Vec<String>) -> Self {
        Self {
            problems,
            details: ErrorDetails::default(),
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.details.code = Some(code);
        self
    }

    pub fn with_at(mut self, at: impl Into<String>) -> Self {
        self.details = self.details.at(at);
        self
    }

    pub fn with_why(mut self, why: impl Into<String>) -> Self {
        self.details = self.details.why(why);
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.details.hint = Some(hint.into());
        self
    }

    pub fn with_next(mut self, command: impl Into<String>) -> Self {
        self.details.next.push(command.into());
        self
    }

    pub fn with_exit_code(mut self, exit_code: u8) -> Self {
        self.details.exit_code = Some(exit_code);
        self
    }
}

fn render(problems: &[String]) -> String {
    match problems {
        [one] => one.clone(),
        many => {
            let mut out = format!("{} configuration problems:", many.len());
            for problem in many {
                out.push_str("\n  - ");
                out.push_str(problem);
            }
            out
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FetchError {
    #[error("not found: {url}")]
    NotFound { url: String },
    #[error("cannot reach {url}: {reason}")]
    Unreachable { url: String, reason: String },
}

impl FetchError {
    pub fn details(&self) -> ErrorDetails {
        match self {
            Self::NotFound { .. } => ErrorDetails::new("network.not_found")
                .hint("check the remote URL and reference, then retry"),
            Self::Unreachable { .. } => ErrorDetails::new("network.unreachable")
                .hint("check network access to the remote host, then retry"),
        }
    }
}

#[cfg(test)]
pub(crate) fn assert_error_golden(
    err: &anyhow::Error,
    code: &str,
    at: &str,
    masks: &[(&std::path::Path, &str)],
) {
    let report = error_report(err);
    assert_eq!(report.code, code, "{err:#}");
    assert_eq!(report.exit_code, EXIT_FAILURE);
    assert_eq!(report.at.as_deref(), Some(at));
    assert!(report.hint.as_ref().is_some_and(|hint| !hint.is_empty()));
    assert!(!report.next.is_empty());
    let document = error_document(err, &report);
    let mut actual = format!("{}\n", serde_json::to_string_pretty(&document).unwrap());
    for (path, mask) in masks {
        actual = actual.replace(path.to_str().unwrap(), mask);
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/errors")
        .join(format!("{code}.json"));
    if std::env::var_os("LUNAR_BLESS").is_some_and(|value| value == "1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
    } else {
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(
            actual,
            expected,
            "{} (LUNAR_BLESS=1 rewrites it)",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[test]
    fn outermost_explicit_code_wins_through_contexts() {
        let inner = ConfigError::new("unknown profile")
            .with_code("profile.unknown")
            .with_hint("choose a profile")
            .with_next("lunar profile --help");
        let err = anyhow::Error::new(inner)
            .context("planning build")
            .coded(
                ErrorDetails::new("build.failed")
                    .hint("check the build inputs")
                    .next("lunar doctor"),
            )
            .context("running command");
        let report = error_report(&err);
        assert_eq!(report.code, "build.failed");
        assert_eq!(report.hint.as_deref(), Some("check the build inputs"));
        assert_eq!(report.next, ["lunar doctor"]);
        assert_eq!(report.exit_code, EXIT_CONFIG);
    }

    #[test]
    fn coded_layers_preserve_alternate_display() {
        let err = anyhow::anyhow!("root cause")
            .context("inner")
            .context("outer");
        let before = format!("{err:#}");
        let err = err
            .coded(ErrorDetails::new("runtime.inner"))
            .coded(ErrorDetails::new("runtime.outer"));
        assert_eq!(format!("{err:#}"), before);
        assert_eq!(error_report(&err).code, "runtime.outer");
        let err = err.context("command");
        assert_eq!(format!("{err:#}"), format!("command: {before}"));
        assert_eq!(error_report(&err).code, "runtime.outer");
    }

    #[test]
    fn config_builders_preserve_the_message() {
        let err = ConfigError::many(vec!["first".into(), "second".into()]);
        let before = err.to_string();
        let err = err
            .with_code("config.broken")
            .with_hint("fix the configuration")
            .with_next("lunar doctor")
            .with_exit_code(3);
        assert_eq!(format!("{:#}", anyhow::Error::new(err.clone())), before);
        assert_eq!(error_report(&err.into()).exit_code, 3);
    }

    #[test]
    fn fallback_rules_cover_config_fetch_and_runtime_errors() {
        let cases = [
            (
                anyhow::Error::new(ConfigError::new("bad config")),
                "config.invalid",
                EXIT_CONFIG,
            ),
            (
                anyhow::Error::new(FetchError::NotFound {
                    url: "https://example.invalid/missing".into(),
                }),
                "network.not_found",
                EXIT_FAILURE,
            ),
            (
                anyhow::Error::new(FetchError::Unreachable {
                    url: "https://example.invalid".into(),
                    reason: "offline".into(),
                }),
                "network.unreachable",
                EXIT_FAILURE,
            ),
            (anyhow::anyhow!("failed"), "runtime.failed", EXIT_FAILURE),
        ];
        for (err, code, exit_code) in cases {
            let report = error_report(&err.context("command"));
            assert_eq!(report.code, code);
            assert_eq!(report.exit_code, exit_code);
            assert!(report.hint.is_none());
            assert!(report.next.is_empty());
        }
    }

    #[test]
    fn default_code_classifies_runtime_failure() {
        let result: anyhow::Result<()> = Err(anyhow::anyhow!("failed").context("running"));
        let err = result
            .default_code(ErrorDetails::new("runtime.custom"))
            .unwrap_err();
        assert_eq!(error_report(&err).code, "runtime.custom");
        assert_eq!(format!("{err:#}"), "running: failed");
    }

    #[test]
    fn default_code_preserves_explicit_code() {
        let err = anyhow::anyhow!("failed")
            .coded(ErrorDetails::new("runtime.inner").next("lunar doctor"))
            .context("running");
        let before = error_report(&err);
        let err = err.default_code(ErrorDetails::new("runtime.custom"));
        assert_eq!(error_report(&err), before);
    }

    #[test]
    fn default_code_preserves_config_fallback() {
        let result: Result<(), ConfigError> = Err(ConfigError::new("bad config"));
        let err = result
            .default_code(ErrorDetails::new("runtime.custom"))
            .unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "config.invalid");
        assert_eq!(report.exit_code, EXIT_CONFIG);
    }

    #[test]
    fn default_code_preserves_fetch_fallbacks() {
        let cases = [
            (
                FetchError::NotFound { url: "url".into() },
                "network.not_found",
            ),
            (
                FetchError::Unreachable {
                    url: "url".into(),
                    reason: "offline".into(),
                },
                "network.unreachable",
            ),
        ];
        for (cause, code) in cases {
            let err = anyhow::Error::new(cause)
                .context("fetching")
                .default_code(ErrorDetails::new("runtime.custom"));
            assert_eq!(error_report(&err).code, code);
        }
    }

    #[test]
    fn explicit_codes_and_exit_codes_override_fallbacks() {
        let result: Result<(), ConfigError> = Err(ConfigError::new("bad config"));
        let err = result
            .context("loading")
            .coded(ErrorDetails::new("runtime.custom").exit_code(1))
            .unwrap_err();
        assert_eq!(error_report(&err).code, "runtime.custom");
        assert_eq!(error_report(&err).exit_code, 1);
        let err = err.coded(ErrorDetails::new("runtime.outer"));
        assert_eq!(error_report(&err).exit_code, EXIT_CONFIG);
        assert_eq!(format!("{err:#}"), "loading: bad config");
    }

    #[test]
    fn location_joins_file_line_and_key() {
        assert_eq!(location("a.toml", None, None), "a.toml");
        assert_eq!(location("a.toml", Some(3), None), "a.toml:3");
        assert_eq!(
            location("profiles/p.toml", Some(3), Some("source")),
            "profiles/p.toml:3: source"
        );
        assert_eq!(location("p.toml", None, Some("source")), "p.toml: source");
        assert_eq!(location("", None, Some("mm/x")), "mm/x");
    }

    #[test]
    fn at_and_why_come_from_the_outermost_layer_that_gives_them() {
        let inner = ConfigError::new("unknown source")
            .with_code("source.unknown")
            .with_at("profiles/p.toml: source")
            .with_why("the source must exist");
        let err = anyhow::Error::new(inner)
            .context("loading")
            .coded(ErrorDetails::new("build.failed").hint("check the build inputs"));
        let report = error_report(&err);
        assert_eq!(report.code, "build.failed");
        assert_eq!(report.at.as_deref(), Some("profiles/p.toml: source"));
        assert_eq!(report.why.as_deref(), Some("the source must exist"));
        assert_eq!(report.hint.as_deref(), Some("check the build inputs"));
        let err = err.coded(ErrorDetails::new("build.outer").at("lunar.toml"));
        let report = error_report(&err);
        assert_eq!(report.at.as_deref(), Some("lunar.toml"));
        assert_eq!(report.why.as_deref(), Some("the source must exist"));
        let plain = error_report(&anyhow::anyhow!("failed"));
        assert!(plain.at.is_none() && plain.why.is_none());
        // A layer without a code still gives its place and hint to a
        // runtime error.
        let err = anyhow::anyhow!("make failed")
            .coded(
                ErrorDetails::default()
                    .at("build.log:7")
                    .hint("read the log"),
            )
            .context("building")
            .coded(ErrorDetails::new("build.failed"));
        let report = error_report(&err);
        assert_eq!(report.code, "build.failed");
        assert_eq!(report.at.as_deref(), Some("build.log:7"));
        assert_eq!(report.hint.as_deref(), Some("read the log"));
    }

    #[test]
    fn uncoded_layers_do_not_hide_an_explicit_config_code() {
        let inner = ConfigError::new("missing").with_code("source.unknown");
        let err = anyhow::Error::new(inner)
            .context("configuration")
            .coded(ErrorDetails::default())
            .context("command");
        assert_eq!(error_report(&err).code, "source.unknown");
        assert_eq!(error_report(&err).exit_code, EXIT_CONFIG);
    }
}
