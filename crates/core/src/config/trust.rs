// SPDX-License-Identifier: Apache-2.0
//! Source trust: `trust.toml` at the project root lists the repositories
//! the project trusts. Every URL that `lunar.toml`, `lunar.lock` or the
//! project's own files name must be in it, except lunar's defaults in
//! their own role; commands that load the project check that ([`check`]),
//! and [`Lock::save`] asks before it writes a lock with sources that are
//! new or changed ([`guard`]).
//!
//! Trust decides which repositories the project names. What is built from
//! them is pinned by the commits of the lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use toml::Spanned;

use super::lock::{FROM_PROJECT, LOCK_FILE, Lock, LockedPlugin, LockedToolchain};
use super::{
    Ak3, PROJECT_FILE, Project, Qemu, Repo, Source, TOOLCHAINS_FILE, Toolchains, source_file,
};
use crate::infra::error::{ConfigError, location};
use crate::plugin::Permission;
use crate::tool::project_template;

pub const TRUST_FILE: &str = "trust.toml";
pub const TRUST_SCHEMA: u32 = 1;

const HEADER: &str = "# The repositories this project trusts: every repository URL that lunar.toml, lunar.lock or the\n\
# project's own files name, other than lunar's defaults in their own role (docs/en/spec/trust.md in\n\
# the build repository). `plugins`: the most a plugin from that repository may do: none (default),\n\
# sandbox, network or host.\n";

/// The most a plugin that a trusted repository brings may do: the cap of
/// the permission of each plugin that lunar.lock locks from it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginLevel {
    #[default]
    None,
    Sandbox,
    Network,
    Host,
}

impl PluginLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginLevel::None => "none",
            PluginLevel::Sandbox => "sandbox",
            PluginLevel::Network => "network",
            PluginLevel::Host => "host",
        }
    }

    fn is_none(&self) -> bool {
        *self == PluginLevel::None
    }

    /// `host (not isolated)` for host, the level otherwise: how a level is
    /// shown where it is granted.
    pub fn shown(self) -> &'static str {
        match self {
            PluginLevel::Host => "host (not isolated)",
            other => other.as_str(),
        }
    }

    /// What granting the level gives a plugin beyond its name, said where
    /// it is granted: network shares the host's network namespace, host
    /// is no isolation at all.
    pub fn note(self) -> Option<&'static str> {
        match self {
            PluginLevel::None | PluginLevel::Sandbox => None,
            PluginLevel::Network => Some(
                "a network plugin shares the host's network: it reaches services on the host's \
                 loopback and its abstract Unix sockets, such as an X11 display that admits local \
                 clients",
            ),
            PluginLevel::Host => Some("a host plugin runs on the host, not isolated"),
        }
    }
}

/// The `note:` lines of [`PluginLevel::note`] for `levels`, each once.
pub fn level_notes(levels: impl IntoIterator<Item = PluginLevel>) -> String {
    levels
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(PluginLevel::note)
        .map(|note| format!("note: {note}\n"))
        .collect()
}

impl fmt::Display for PluginLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PluginLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(PluginLevel::None),
            "sandbox" => Ok(PluginLevel::Sandbox),
            "network" => Ok(PluginLevel::Network),
            "host" => Ok(PluginLevel::Host),
            other => Err(format!(
                "unknown plugin level {other:?} (expected none, sandbox, network or host)"
            )),
        }
    }
}

/// One entry of `trusted`; `url` is in the normalized form
/// `host[:port]/path` ([`normalize`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustEntry {
    pub url: String,
    #[serde(default, skip_serializing_if = "PluginLevel::is_none")]
    pub plugins: PluginLevel,
    /// Whether the repository may put code into the kernel build: a
    /// repository with features needs it, that is a vendor locked at one
    /// commit (an entry without `ref`) that is the `lunar` vendor or whose
    /// root vendor.toml sets `namespace`. A vendor of a source repository
    /// (an entry with `ref`) needs none: its kind is written by hand in
    /// lunar.toml and cannot change with a commit. Not written when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub features: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// `trust.toml`; empty when the project has none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trust {
    pub trusted: Vec<TrustEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTrust {
    schema: Spanned<u32>,
    #[serde(default)]
    trusted: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    url: Spanned<String>,
    #[serde(default)]
    plugins: PluginLevel,
    #[serde(default)]
    features: bool,
}

#[derive(Serialize)]
struct Written<'a> {
    schema: u32,
    trusted: &'a [TrustEntry],
}

/// What [`Trust::add`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Added {
    Added,
    Updated,
    Unchanged,
}

impl Trust {
    pub fn path(root: &Path) -> PathBuf {
        root.join(TRUST_FILE)
    }

    pub fn exists(root: &Path) -> bool {
        Self::path(root).is_file()
    }

    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(Self::path(root)) {
            Ok(text) => Self::parse(&text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(invalid(
                vec![format!("{TRUST_FILE}: cannot read: {err}")],
                None,
            )),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: RawTrust = toml::from_str(text).map_err(|err| {
            invalid(
                vec![format!("{TRUST_FILE}: {}", err.to_string().trim_end())],
                crate::config::toml_error_line(text, &err),
            )
        })?;
        let line = |span: std::ops::Range<usize>| line_at(text, span.start);
        let mut problems = Vec::new();
        let mut first_line = None;
        if *raw.schema.get_ref() != TRUST_SCHEMA {
            problems.push(format!(
                "{TRUST_FILE}: unsupported schema {} (this lunar reads schema {TRUST_SCHEMA})",
                raw.schema.get_ref()
            ));
            first_line = first_line.or(Some(line(raw.schema.span())));
        }
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut trusted = Vec::new();
        for entry in raw.trusted {
            let at = line(entry.url.span());
            let url = entry.url.into_inner();
            let normalized = match parse_normalized(&url) {
                Ok(normalized) => normalized,
                Err(reason) => {
                    problems.push(format!("{TRUST_FILE}:{at}: url {url:?} {reason}"));
                    first_line = first_line.or(Some(at));
                    continue;
                }
            };
            if let Some(earlier) = seen.get(&normalized) {
                problems.push(format!(
                    "{TRUST_FILE}:{at}: url {url:?} is {normalized}, which line {earlier} already lists"
                ));
                first_line = first_line.or(Some(at));
                continue;
            }
            seen.insert(normalized.clone(), at);
            trusted.push(TrustEntry {
                url: normalized,
                plugins: entry.plugins,
                features: entry.features,
            });
        }
        if problems.is_empty() {
            Ok(Self { trusted })
        } else {
            Err(invalid(problems, first_line))
        }
    }

    /// The entry of the normalized URL `normalized`.
    pub fn entry(&self, normalized: &str) -> Option<&TrustEntry> {
        self.trusted.iter().find(|entry| entry.url == normalized)
    }

    /// Whether the repository URL `url` (as a project or lock writes it) is
    /// trusted; a URL that [`normalize`] rejects never is.
    pub fn is_trusted(&self, url: &str) -> bool {
        normalize(url).is_ok_and(|normalized| self.entry(&normalized).is_some())
    }

    /// Trusts the normalized URL `normalized`; `plugins` replaces the level
    /// of an entry that exists, `None` keeps it (or `none` for a new entry).
    pub fn add(&mut self, normalized: &str, plugins: Option<PluginLevel>) -> Added {
        match self
            .trusted
            .iter_mut()
            .find(|entry| entry.url == normalized)
        {
            Some(entry) => match plugins {
                Some(level) if level != entry.plugins => {
                    entry.plugins = level;
                    Added::Updated
                }
                _ => Added::Unchanged,
            },
            None => {
                self.trusted.push(TrustEntry {
                    url: normalized.to_string(),
                    plugins: plugins.unwrap_or_default(),
                    features: false,
                });
                Added::Added
            }
        }
    }

    /// Lets the normalized URL `normalized` put code into the kernel
    /// build (`features = true`), adding its entry when there is none.
    pub fn add_features(&mut self, normalized: &str) -> Added {
        let added = self.add(normalized, None);
        match self
            .trusted
            .iter_mut()
            .find(|entry| entry.url == normalized)
        {
            Some(entry) if !entry.features => {
                entry.features = true;
                if added == Added::Added {
                    Added::Added
                } else {
                    Added::Updated
                }
            }
            _ => added,
        }
    }

    /// Whether the repository URL `url` (as a project or lock writes it)
    /// may put code into the kernel build: its entry has `features = true`.
    pub fn has_features(&self, url: &str) -> bool {
        normalize(url)
            .is_ok_and(|normalized| self.entry(&normalized).is_some_and(|entry| entry.features))
    }

    pub fn to_toml(&self) -> Result<String> {
        let mut trusted = self.trusted.clone();
        trusted.sort_by(|a, b| a.url.cmp(&b.url));
        let body = toml::to_string(&Written {
            schema: TRUST_SCHEMA,
            trusted: &trusted,
        })
        .context("cannot serialize trust.toml")?;
        lunar_style::fix(&format!("{HEADER}{body}")).context("cannot lay out trust.toml")
    }

    /// Writes trust.toml through `trust.toml.new`, which is created anew
    /// (a stale one, or a link planted there, is removed first) and then
    /// renamed over the file.
    pub fn save(&self, root: &Path) -> Result<()> {
        let text = self.to_toml()?;
        let path = Self::path(root);
        let staging = root.join(format!("{TRUST_FILE}.new"));
        write_new(&staging, &text)?;
        fs::rename(&staging, &path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    }
}

/// Writes `text` to `path` as a new file: whatever is at `path` (a stale
/// file or a symbolic link) is removed first, and the file is created with
/// `create_new`, so the write never follows a link.
pub(crate) fn write_new(path: &Path, text: &str) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("cannot remove {}", path.display())),
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))
}

fn invalid(problems: Vec<String>, line: Option<usize>) -> ConfigError {
    ConfigError::many(problems)
        .with_at(location(TRUST_FILE, line, None))
        .with_code("trust.invalid")
        .with_why(format!(
            "{TRUST_FILE} has `schema = {TRUST_SCHEMA}` and a `trusted` list of {{ url, plugins, \
             features }} entries, one per repository, each url written as host[:port]/path; \
             plugins is none, sandbox, network or host, and features is true or false"
        ))
        .with_hint("fix trust.toml as the message says and retry")
        .with_next("lunar trust list")
}

fn line_at(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Whether `host` is a DNS name: ASCII letters, digits, `.` and `-`, not
/// starting or ending with `.` or `-`.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit())
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `host[:port]` with the host lower-cased.
fn authority(text: &str) -> Result<String, String> {
    let (host, port) = match text.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    };
    if !valid_host(host) {
        return Err(format!("has no valid host name ({host:?})"));
    }
    match port {
        Some(port) if !valid_port(port) => Err(format!("has an invalid port {port:?}")),
        Some(port) => Ok(format!("{}:{port}", host.to_ascii_lowercase())),
        None => Ok(host.to_ascii_lowercase()),
    }
}

/// The repository path: without trailing `/` and one trailing `.git`; it
/// must have a segment and no empty, `.` or `..` segment, and none of
/// `?`, `#`, `\`, `@`, whitespace, control or non-ASCII characters.
fn repo_path(path: &str) -> Result<String, String> {
    if let Some(c) = path
        .chars()
        .find(|c| matches!(c, '?' | '#' | '\\' | '@') || !c.is_ascii_graphic())
    {
        return Err(format!("has {c:?} in its path"));
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty() {
        return Err("has no repository path".to_string());
    }
    if path
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err("has an empty, '.' or '..' part in its path".to_string());
    }
    Ok(path.to_string())
}

/// The form in which a repository URL is compared and stored in
/// trust.toml: `host[:port]/path`. Only these URLs are accepted:
/// `https://host[:port]/path`, `ssh://[user@]host[:port]/path` and
/// `user@host:path`. The scheme and the user are dropped, the host is
/// lower-cased, and a trailing `/` and one trailing `.git` are removed.
/// Anything else (a query, a fragment, a backslash, whitespace or control
/// characters, a user on an https URL, `file://`, a local path) is an
/// error that says why.
pub fn normalize(url: &str) -> Result<String, String> {
    if let Some(c) = url.chars().find(|c| !c.is_ascii_graphic()) {
        return Err(format!("has {c:?} in it"));
    }
    if let Some(c) = url.chars().find(|c| matches!(c, '?' | '#' | '\\')) {
        return Err(format!("has {c:?} in it"));
    }
    let (rest, user_allowed) = if let Some(rest) = url.strip_prefix("https://") {
        (rest, false)
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        (rest, true)
    } else if url.contains("://") {
        return Err("must be an https://, ssh:// or user@host:path URL".to_string());
    } else {
        // `user@host:path`.
        let Some((user, rest)) = url.split_once('@') else {
            return Err("must be an https://, ssh:// or user@host:path URL".to_string());
        };
        let Some((host, path)) = rest.split_once(':') else {
            return Err("must be an https://, ssh:// or user@host:path URL".to_string());
        };
        if !valid_user(user) {
            return Err(format!("has an invalid user {user:?}"));
        }
        if !valid_host(host) {
            return Err(format!("has no valid host name ({host:?})"));
        }
        if path.starts_with('/') {
            return Err("names an absolute path; write ssh://host/path".to_string());
        }
        return Ok(format!(
            "{}/{}",
            host.to_ascii_lowercase(),
            repo_path(path)?
        ));
    };
    let (authority_text, path) = rest
        .split_once('/')
        .ok_or_else(|| "has no repository path".to_string())?;
    let host_port = match authority_text.split_once('@') {
        Some(_) if !user_allowed => {
            return Err("has a user, which an https URL must not".to_string());
        }
        Some((user, host_port)) => {
            if !valid_user(user) {
                return Err(format!("has an invalid user {user:?}"));
            }
            host_port
        }
        None => authority_text,
    };
    Ok(format!("{}/{}", authority(host_port)?, repo_path(path)?))
}

/// A URL already in the normalized form `host[:port]/path`, as trust.toml
/// stores it, returned with its host lower-cased. A full URL is refused
/// with the form to write instead.
pub fn parse_normalized(text: &str) -> Result<String, String> {
    let reject = |reason: String| match normalize(text) {
        Ok(normalized) => Err(format!("must be written as {normalized:?}")),
        Err(_) => Err(reason),
    };
    if let Some(c) = text
        .chars()
        .find(|c| !c.is_ascii_graphic() || matches!(c, '?' | '#' | '\\' | '@'))
    {
        return reject(format!("has {c:?} in it"));
    }
    if text.contains("://") {
        return reject("must be written as host[:port]/path".to_string());
    }
    let Some((authority_text, path)) = text.split_once('/') else {
        return reject("must be written as host[:port]/path".to_string());
    };
    let host_port = authority(authority_text);
    let path = repo_path(path);
    match (host_port, path) {
        (Ok(host_port), Ok(path)) => {
            let normalized = format!("{host_port}/{path}");
            // `.git` or a trailing `/` are not part of the stored form.
            if normalized.len() != text.len() {
                return Err(format!("must be written as {normalized:?}"));
            }
            Ok(normalized)
        }
        (Err(reason), _) | (_, Err(reason)) => reject(reason),
    }
}

/// `url` (or another string of a lock) as written, for a terminal: every
/// character other than printable ASCII and the space is escaped
/// (`\u{1b}`), so that it cannot move the cursor or hide part of itself.
pub fn display_url(url: &str) -> String {
    url.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c.to_string()
            } else {
                c.escape_default().to_string()
            }
        })
        .collect()
}

/// `url` (as a project or lock writes it) for an error text: its user
/// information, query and fragment hidden ([`crate::infra::git`]'s
/// redaction of a URL argument, which hides an ambiguous one whole), then
/// escaped as [`display_url`] does.
pub fn redacted(url: &str) -> String {
    display_url(&crate::infra::git::redact_url_argument(url))
}

/// `text` quoted for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `lunar trust add '<url>'`, with `--plugins <level>` when the locked
/// plugins need a level above `none`.
pub fn add_command(normalized: &str, plugins: Option<PluginLevel>) -> String {
    add_command_for(normalized, plugins, false)
}

/// [`add_command`], with `--features` when the repository puts code into
/// the kernel build and its entry needs `features = true`.
pub fn add_command_for(normalized: &str, plugins: Option<PluginLevel>, features: bool) -> String {
    let mut command = format!("lunar trust add {}", shell_quote(normalized));
    if let Some(level) = plugins.filter(|level| *level > PluginLevel::None) {
        command.push_str(&format!(" --plugins {level}"));
    }
    if features {
        command.push_str(" --features");
    }
    command
}

/// What a repository with features does, said where its trust is asked
/// for or missing.
pub const PUTS_CODE: &str = "puts code into the kernel build";

/// The `trust.unconfirmed` error when a repository with features (a
/// vendor locked at one commit that is the `lunar` vendor, or whose root
/// vendor.toml sets `namespace`) is read from `url` (as lunar.toml writes
/// it, at `at`) and trust.toml does not
/// let it put code into the kernel build: its entry, if it has one, lacks
/// `features = true`. Checked where a vendor is read, not when the project
/// loads: the kind of a repository is in its files.
pub fn check_features(trust: &Trust, url: &str, at: &str) -> Result<(), ConfigError> {
    if trust.has_features(url) {
        return Ok(());
    }
    let (subject, next) = match normalize(url) {
        Ok(normalized) => {
            let next = add_command_for(&normalized, None, true);
            (normalized, Some(next))
        }
        Err(reason) => (format!("\"{}\" ({reason})", redacted(url)), None),
    };
    let mut err = ConfigError::new(format!(
        "{at}: {subject} {PUTS_CODE}, but {TRUST_FILE} has no features = true for it"
    ))
    .with_at(at.to_string())
    .with_code("trust.unconfirmed")
    .with_why(format!(
        "a repository with features (lunar's, or one whose root vendor.toml sets namespace) puts \
         C sources and patches into the kernel build, and a patch can change the kernel's \
         Makefiles, which run on the build machine: its entry in {TRUST_FILE} needs \
         features = true"
    ))
    .with_hint(
        "check the repository, then confirm it with `lunar trust add <url> --features`, which \
         first checks that the commits lunar.lock locks from it are on the main branch of its URL",
    );
    if let Some(next) = next {
        err = err.with_next(next);
    }
    Err(err)
}

/// The normalized URLs of lunar's defaults, by role. A default needs no
/// trust in its own role only: the URLs of the source templates for a
/// project source, the toolchain repositories of the toolchains.toml
/// template for a toolchain ([`project_template`]), the default AnyKernel3
/// for `[ak3]`, the default BusyBox for `[qemu]`. They come with the lunar
/// that the lock pins.
struct Defaults {
    sources: BTreeSet<String>,
    toolchains: BTreeSet<String>,
    ak3: String,
    busybox: String,
}

fn defaults() -> &'static Defaults {
    static DEFAULTS: OnceLock<Defaults> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let mut sources = BTreeSet::new();
        for (_, text) in project_template::SOURCES {
            if let Ok(source) = toml::from_str::<Source>(text) {
                for (_, url) in source_urls(&source) {
                    sources.extend(normalize(url).ok());
                }
            }
        }
        let mut toolchains = BTreeSet::new();
        if let Ok(parsed) = toml::from_str::<Toolchains>(project_template::TOOLCHAINS) {
            for component in parsed.component.values() {
                toolchains.extend(normalize(&component.repo).ok());
            }
        }
        Defaults {
            sources,
            toolchains,
            ak3: normalize(&Ak3::default().repo).unwrap_or_default(),
            busybox: normalize(&Qemu::default().busybox_url).unwrap_or_default(),
        }
    })
}

/// Whether `url` is one of lunar's defaults for an entry of `kind`; a
/// `vendor` or `external` never is.
pub fn is_default(kind: &str, url: &str) -> bool {
    let Ok(normalized) = normalize(url) else {
        return false;
    };
    let defaults = defaults();
    match kind {
        "source" => defaults.sources.contains(&normalized),
        "toolchain" => defaults.toolchains.contains(&normalized),
        "ak3" => defaults.ak3 == normalized,
        "busybox" => defaults.busybox == normalized,
        "tool" => normalize(crate::tool::OFFICIAL_URL).is_ok_and(|official| official == normalized),
        "index" => {
            normalize(crate::index::OFFICIAL_INDEX).is_ok_and(|official| official == normalized)
        }
        _ => false,
    }
}

/// Every URL a source description names, with its key.
pub(crate) fn source_urls(source: &Source) -> Vec<(&'static str, &str)> {
    let mut urls = Vec::new();
    match &source.repo {
        Repo::Git { url, .. } | Repo::Manifest { url, .. } => urls.push(("repo.url", url.as_str())),
        Repo::Repos { projects, .. } => {
            for project in projects {
                urls.push(("repo.projects.url", project.url.as_str()));
            }
        }
    }
    if let Some(manifest) = &source.toolchain.manifest {
        urls.push(("toolchain.manifest.url", manifest.url.as_str()));
    }
    urls
}

/// A source that needs trust, and where it is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Required {
    /// `vendor`, `external`, `devices`, `source`, `toolchain`, `ak3`,
    /// `busybox`, `index`, `plugin` or `tool`.
    pub kind: &'static str,
    /// The vendor, external or source ID, the normalized URL of a device
    /// data repository, the toolchain component, `ak3`,
    /// `busybox`, the plugin name or `lunar`.
    pub id: String,
    /// The URL as written.
    pub url: String,
    /// [`normalize`] of `url`, the form trust.toml stores; `None` when the
    /// URL is not accepted.
    pub normalized: Option<String>,
    /// The declaring party, `project`.
    pub from: String,
    /// Where it is written: the lunar.toml or lock entry, or the project
    /// file and key.
    pub at: String,
    /// The permission of a locked plugin, which the `plugins` level of
    /// its repository's trust.toml entry caps; `host` for a build
    /// repository of lunar other than its own (`tool`), which
    /// `lunar tool install` builds and runs on the host; `None` for other
    /// sources.
    pub permission: Option<Permission>,
}

/// Every source that the project or `lock` names, other than lunar's
/// defaults in their own role: the `vendor`, `external` and `devices`
/// entries of lunar.toml and of the lock, the repositories of the project's own
/// `sources/*.toml` and `toolchains.toml` and of the lock's toolchains,
/// `[ak3] repo` (lunar.toml and lock), `[qemu] busybox_url`, the plugins
/// of the lock with the URL of the vendor that declares them, and the
/// build repository of lunar
/// (`[tool] url` of lunar.toml, `[lunar] url` of the lock), at `host`.
pub fn required(project: &Project, lock: &Lock) -> Vec<Required> {
    let mut out = Vec::new();
    let mut push = |kind: &'static str, id: &str, url: &str, from: &str, at: String| {
        if is_default(kind, url) {
            return;
        }
        out.push(Required {
            kind,
            id: id.to_string(),
            url: url.to_string(),
            normalized: normalize(url).ok(),
            from: from.to_string(),
            at,
            permission: None,
        });
    };
    let config = &project.config;
    for vendor in &config.vendors {
        let at = location(PROJECT_FILE, None, Some(&format!("vendor {}", vendor.id)));
        push("vendor", &vendor.id, &vendor.url, FROM_PROJECT, at);
    }
    for vendor in &lock.vendors {
        let at = location(LOCK_FILE, None, Some(&format!("vendor {}", vendor.id)));
        push("vendor", &vendor.id, &vendor.url, &vendor.from, at);
    }
    for external in &config.externals {
        let at = location(
            PROJECT_FILE,
            None,
            Some(&format!("external {}", external.id)),
        );
        push("external", &external.id, &external.url, FROM_PROJECT, at);
    }
    for external in &lock.externals {
        let at = location(LOCK_FILE, None, Some(&format!("external {}", external.id)));
        push("external", &external.id, &external.url, &external.from, at);
    }
    for (id, source) in &project.sources {
        let file = source_file(id);
        for (key, url) in source_urls(source) {
            push(
                "source",
                id,
                url,
                FROM_PROJECT,
                location(&file, None, Some(key)),
            );
        }
    }
    for (name, component) in &project.toolchains.component {
        let key = format!("component.{name}.repo");
        let at = location(TOOLCHAINS_FILE, None, Some(&key));
        push("toolchain", name, &component.repo, FROM_PROJECT, at);
    }
    for toolchain in &lock.toolchains {
        let key = format!("toolchain {} {}", toolchain.component, toolchain.reference);
        let at = location(LOCK_FILE, None, Some(&key));
        push(
            "toolchain",
            &toolchain.component,
            &toolchain.repo,
            FROM_PROJECT,
            at,
        );
    }
    for data in &config.device_data {
        let id = normalize(&data.url).unwrap_or_else(|_| data.url.clone());
        let at = location(PROJECT_FILE, None, Some(&format!("devices {id}")));
        push("devices", &id, &data.url, FROM_PROJECT, at);
    }
    for data in &lock.devices {
        let id = normalize(&data.url).unwrap_or_else(|_| data.url.clone());
        let at = location(LOCK_FILE, None, Some(&format!("devices {id}")));
        push("devices", &id, &data.url, &data.from, at);
    }
    for index in &config.indexes {
        let at = location(PROJECT_FILE, None, Some(&format!("index {}", index.name)));
        push("index", &index.name, &index.url, FROM_PROJECT, at);
    }
    let at = location(PROJECT_FILE, None, Some("ak3.repo"));
    push("ak3", "ak3", &config.ak3.repo, FROM_PROJECT, at);
    if let Some(ak3) = &lock.ak3 {
        let at = location(LOCK_FILE, None, Some("ak3"));
        push("ak3", "ak3", &ak3.repo, FROM_PROJECT, at);
    }
    let at = location(PROJECT_FILE, None, Some("qemu.busybox_url"));
    push(
        "busybox",
        "busybox",
        &config.qemu.busybox_url,
        FROM_PROJECT,
        at,
    );
    for plugin in &lock.plugins {
        let url = plugin_url(lock, &plugin.from).unwrap_or_default();
        out.push(Required {
            kind: "plugin",
            id: plugin.name.clone(),
            normalized: normalize(&url).ok(),
            url,
            from: plugin.from.clone(),
            at: location(LOCK_FILE, None, Some(&format!("plugin {}", plugin.name))),
            permission: Some(plugin.permission),
        });
    }
    let tool_urls = [
        config
            .tool
            .url
            .as_deref()
            .map(|url| (url, location(PROJECT_FILE, None, Some("tool.url")))),
        lock.lunar
            .as_ref()
            .and_then(|tool| tool.url.as_deref())
            .map(|url| (url, location(LOCK_FILE, None, Some("lunar")))),
    ];
    for (url, at) in tool_urls.into_iter().flatten() {
        if is_default("tool", url) {
            continue;
        }
        out.push(Required {
            kind: "tool",
            id: "lunar".to_string(),
            url: url.to_string(),
            normalized: normalize(url).ok(),
            from: FROM_PROJECT.to_string(),
            at,
            permission: Some(Permission::Host),
        });
    }
    out
}

/// The URL of the vendor that `from` (`vendor:<id>`) of a locked plugin
/// names in `lock`; `None` for any other `from`, or when the lock has no
/// such vendor: then no trust.toml entry matches.
fn plugin_url(lock: &Lock, from: &str) -> Option<String> {
    from.strip_prefix("vendor:")
        .and_then(|id| lock.vendor(id))
        .map(|vendor| vendor.url.clone())
}

/// The `plugins` level that each repository's locked plugins need: the
/// highest permission of its plugins, by normalized URL.
pub fn needed_levels(required: &[Required]) -> BTreeMap<String, PluginLevel> {
    let mut levels: BTreeMap<String, PluginLevel> = BTreeMap::new();
    for r in required {
        if let (Some(permission), Some(url)) = (r.permission, &r.normalized) {
            let level = levels.entry(url.clone()).or_default();
            *level = (*level).max(permission.level());
        }
    }
    levels
}

/// One source a build used that is not one of lunar's defaults, for
/// `trust` in build.json.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct TrustUse {
    pub kind: &'static str,
    pub url: String,
    pub from: String,
    /// The plugin name of a `plugin` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The permission of a `plugin` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<Permission>,
}

/// The sources that need trust ([`required`]) and that a build of the
/// source `source_id` with `toolchains` may use: the vendors, externals and
/// device data repositories that lunar.toml lists (a lock entry it no
/// longer lists, or lists with another URL for that ID, is not used), the
/// build's own source when the project
/// provides it, its toolchain repositories, `[ak3] repo`,
/// `[qemu] busybox_url` and the locked plugins of those vendors, with their
/// permission. Plugin repositories and their plugins are never part of a
/// build. Each kind and normalized URL (and plugin name) is listed
/// once, with the URL as lunar.toml (else the lock) writes it
/// ([`distinct`] of [`used_rows`]).
pub fn used(
    project: &Project,
    lock: &Lock,
    source_id: &str,
    toolchains: &[LockedToolchain],
) -> Vec<TrustUse> {
    distinct(
        used_rows(project, lock, source_id, toolchains)
            .into_iter()
            .map(|(_, u)| u),
    )
}

/// The rows of [`used`] before they are made distinct, in the order of
/// [`required`], each with the ID it belongs to: the vendor, external or
/// source ID, and for a plugin the ID of the vendor that declares it. Two
/// vendors with one URL each keep their row, so that a caller can tell
/// them apart by ID before it shows them.
pub fn used_rows(
    project: &Project,
    lock: &Lock,
    source_id: &str,
    toolchains: &[LockedToolchain],
) -> Vec<(String, TrustUse)> {
    let repos: BTreeSet<&str> = toolchains.iter().map(|t| t.repo.as_str()).collect();
    let config = &project.config;
    let key = |url: &str| normalize(url).unwrap_or_else(|_| url.to_string());
    // The repository lunar.toml names now for each vendor and external ID.
    let vendors: BTreeMap<&str, String> = config
        .vendors
        .iter()
        .map(|v| (v.id.as_str(), key(&v.url)))
        .collect();
    let externals: BTreeMap<&str, String> = config
        .externals
        .iter()
        .map(|e| (e.id.as_str(), key(&e.url)))
        .collect();
    let devices: BTreeSet<String> = config
        .device_data
        .iter()
        .map(|d| normalize(&d.url).unwrap_or_else(|_| d.url.clone()))
        .collect();
    let mut out = Vec::new();
    // required() lists lunar.toml's entries before the lock's.
    for r in required(project, lock) {
        let in_use = match r.kind {
            "source" => r.id == source_id,
            "toolchain" => repos.contains(r.url.as_str()),
            "vendor" => vendors.get(r.id.as_str()) == Some(&key(&r.url)),
            "external" => externals.get(r.id.as_str()) == Some(&key(&r.url)),
            "devices" => devices.contains(&r.id),
            // A plugin of a vendor that lunar.toml lists with that URL.
            "plugin" => r
                .from
                .strip_prefix("vendor:")
                .is_some_and(|id| vendors.get(id) == Some(&key(&r.url))),
            // Not part of a build: a build runs the lunar that runs it,
            // and reads no index.
            "tool" | "index" => false,
            _ => true,
        };
        if !in_use {
            continue;
        }
        let (owner, name) = match r.kind {
            "plugin" => (
                r.from
                    .strip_prefix("vendor:")
                    .unwrap_or(&r.from)
                    .to_string(),
                Some(r.id.clone()),
            ),
            _ => (r.id.clone(), None),
        };
        out.push((
            owner,
            TrustUse {
                kind: r.kind,
                url: r.url,
                from: r.from,
                name,
                permission: r.permission,
            },
        ));
    }
    out
}

/// `uses` with each kind and normalized URL (and plugin name) once, the
/// first of each kept, sorted: what build.json shows.
pub fn distinct(uses: impl IntoIterator<Item = TrustUse>) -> Vec<TrustUse> {
    let mut seen = BTreeSet::new();
    let mut out = BTreeSet::new();
    for u in uses {
        let normalized = normalize(&u.url).unwrap_or_else(|_| u.url.clone());
        if seen.insert((u.kind, normalized, u.name.clone())) {
            out.insert(u);
        }
    }
    out.into_iter().collect()
}

/// The `trust.unconfirmed` error when a source of `project` or `lock` is
/// not in `trust`, or a plugin of the lock has a permission over the
/// `plugins` level of its repository's entry; checked when a command loads
/// the project.
pub fn check(project: &Project, lock: &Lock, trust: &Trust) -> Result<(), ConfigError> {
    let required = required(project, lock);
    let needed = needed_levels(&required);
    let missing: Vec<&Required> = required
        .iter()
        .filter(|source| !trust.is_trusted(&source.url))
        .collect();
    // A plugin of a trusted repository whose permission is over the level.
    let mut over: Vec<(&Required, PluginLevel)> = required
        .iter()
        .filter_map(|source| {
            let permission = source.permission?;
            let entry = trust.entry(source.normalized.as_deref()?)?;
            (permission.level() > entry.plugins).then_some((source, entry.plugins))
        })
        .collect();
    // A locked plugin that the project's plugin of that name overrides
    // never runs, so its row stops nothing: not the
    // listing, and not the `vendor lock` that removes it. The plugins are
    // read only for such a row; when they cannot be read, the row stands.
    if !over.is_empty()
        && let Ok(own) = crate::plugin::own_plugins(project)
    {
        over.retain(|(source, _)| {
            !(source.kind == "plugin" && own.iter().any(|p| p.name == source.id))
        });
    }
    let Some(first) = missing.first().copied().or(over.first().map(|(s, _)| *s)) else {
        return Ok(());
    };
    let mut problems: Vec<String> = missing
        .iter()
        .map(|source| match &source.normalized {
            Some(normalized) => format!("{}: {normalized} is not in {TRUST_FILE}", source.at),
            None => format!(
                "{}: \"{}\" is not an accepted repository URL ({})",
                source.at,
                display_url(&source.url),
                normalize(&source.url).unwrap_err()
            ),
        })
        .collect();
    for (source, level) in &over {
        problems.push(format!(
            "{}: permission {} (from {}) is over plugins = \"{level}\" of {} in {TRUST_FILE}",
            source.at,
            source.permission.map_or("-", Permission::as_str),
            display_url(&source.from),
            source.normalized.as_deref().unwrap_or_default()
        ));
    }
    let mut err = ConfigError::many(problems)
        .with_at(first.at.clone())
        .with_code("trust.unconfirmed")
        .with_why(format!(
            "every repository that lunar.toml, lunar.lock or the project's own files name, other \
             than lunar's defaults in their own role, must be listed in {TRUST_FILE}, and a plugin \
             that lunar.lock locks from a repository may do no more than the plugins level of its \
             entry (none < sandbox < network < host); a build repository of lunar other than its \
             own needs plugins = \"host\", since `lunar tool install` builds and runs it"
        ))
        .with_hint(
            "check each source and plugin, then confirm it with `lunar trust add <url>` (with \
             `--plugins <level>` for a plugin); `lunar trust list` shows every source and where it \
             is written",
        );
    // The URL of the `lunar` vendor, a repository with features, needs
    // `features = true` too, unless its entry has it.
    let features: BTreeSet<&str> = required
        .iter()
        .filter(|source| source.kind == "vendor" && source.id == super::LUNAR_VENDOR)
        .filter_map(|source| source.normalized.as_deref())
        .filter(|url| !trust.entry(url).is_some_and(|entry| entry.features))
        .collect();
    let mut seen = BTreeSet::new();
    let urls = missing
        .iter()
        .copied()
        .chain(over.iter().map(|(s, _)| *s))
        .filter_map(|source| source.normalized.as_deref());
    for url in urls {
        if seen.insert(url) {
            err = err.with_next(add_command_for(
                url,
                needed.get(url).copied(),
                features.contains(url),
            ));
        }
    }
    Err(err)
}

/// How an entry of the lock changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    CommitChanged,
    /// The same URL locked for another ref (the commit may be the same).
    RefChanged,
    UrlChanged,
    /// A plugin read from another directory of its vendor.
    PathChanged,
    /// A plugin locked with another permission.
    PermissionChanged,
    Removed,
    /// A plugin entry that stays as it is but whose permission is over the
    /// `plugins` level of its repository, or a vendor entry of a repository
    /// with features that stays as it is but whose URL has no
    /// `features = true`: every plugin row and every row of a repository
    /// with features of a lock that is written is checked, not only the
    /// changed ones.
    Unchanged,
}

/// One trust-relevant change of a lock: an entry with a URL that is not
/// one of lunar's defaults in its role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffRow {
    /// `vendor`, `external`, `devices`, `source`, `toolchain`, `ak3`,
    /// `plugin` or `tool`.
    pub kind: &'static str,
    /// The vendor or external ID, the normalized URL of a device data
    /// repository, the source ID and ref, the toolchain component,
    /// `ak3`, the plugin name or `lunar`.
    pub id: String,
    pub change: Change,
    /// The URL of the new entry, or of the removed one, as written.
    pub url: String,
    /// The URL before a URL change, as written.
    pub old_url: Option<String>,
    pub old_commit: Option<String>,
    pub new_commit: Option<String>,
    /// The ref before a ref change, or a plugin's directory before a path
    /// change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_ref: Option<String>,
    /// The ref after a ref change, or a plugin's directory after a path
    /// change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_ref: Option<String>,
    pub from: String,
    /// A URL of the entry is not in trust.toml (never set for a removed
    /// entry).
    pub new_source: bool,
    /// A plugin's directory in its vendor repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The permission of a plugin (of the removed entry for a removal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<Permission>,
    /// A plugin's permission before it changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_permission: Option<Permission>,
    /// The `plugins` level that the trust.toml entry of a plugin's
    /// repository needs, when its level now is lower (or there is no
    /// entry): a confirmation raises it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raises: Option<PluginLevel>,
    /// The repository of a vendor row puts code into the kernel build (a
    /// repository with features) and its trust.toml entry has no
    /// `features = true` (or there is no entry): a confirmation adds it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub features: bool,
    /// What `lunar vendor lock` found out about a plugin or vendor row
    /// beyond the two locks; each flag stands beside `raises` and
    /// `features`, whatever the change.
    #[serde(skip_serializing_if = "RowFlags::is_empty")]
    pub flags: RowFlags,
    /// The normalized URLs of the entry that are not in trust.toml.
    #[serde(skip)]
    untrusted: Vec<String>,
}

/// What `lunar vendor lock` checked of a plugin row beyond what the old
/// and the new lock show. Each flag is shown on the row of the plugin and
/// one that needs a confirmation needs it whatever else changed in the
/// row: a row has one [`Change`], but any number of flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RowFlags {
    /// Whether the row's commit is on the main branch of its vendor's URL;
    /// `None` when it was not checked (the row did not change in a way
    /// that needs it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceCheck>,
    /// The vendors of other repositories that the plugin would now act on
    /// and the lock it replaces did not record for it ([`scope_flags`]):
    /// each needs a confirmation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub widens: Vec<String>,
    /// The vendors of other repositories that the replaced lock recorded
    /// for the plugin and the new one does not: a note.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub narrows: Vec<String>,
}

/// The flags of the plugin rows of a lock that is written, by plugin name.
pub type PluginFlags = BTreeMap<String, RowFlags>;

/// What `lunar vendor lock` found out about the rows of a lock that it
/// writes, beyond what the old and the new lock show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockFlags {
    /// The flags of the plugin rows, by plugin name.
    pub plugins: PluginFlags,
    /// The vendor rows of repositories with features (their kind read at
    /// the commit the new lock records), by the name of the row
    /// ([`super::lock::vendor_name`]), each with what was checked of its
    /// commit (`source`; `None` when the row did not need the check). Each
    /// such row whose URL has no `features = true` in trust.toml needs a
    /// confirmation, which adds it.
    pub features: BTreeMap<String, RowFlags>,
    /// The repository of every vendor at the commits of the lock that is
    /// replaced and of the lock that is written, as `lunar vendor lock`
    /// read them: what an old `scope` of a plugin row is judged by
    /// ([`scope_flags`]). `None` for a lock written without reading the
    /// commits (`lunar lock --tool`, say).
    pub owners: Option<Owners>,
}

impl From<PluginFlags> for LockFlags {
    fn from(plugins: PluginFlags) -> Self {
        Self {
            plugins,
            features: BTreeMap::new(),
            owners: None,
        }
    }
}

/// The repositories of the vendors of a lock as its commits have them
/// ([`crate::build::vendor_graph::owners_at`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnerMap {
    /// The vendor rows locked at one commit, as `(id, url, commit)`, that
    /// the map was read at ([`single_rows`]).
    pub rows: Vec<(String, String, String)>,
    /// The URL of the lock row of the repository of each vendor ID: every
    /// vendor (root and members) that a repository with features declares
    /// at its locked commit, and each vendor without features. An entry
    /// whose kind or commit cannot be read gives none, and neither does a
    /// vendor ID that two entries give.
    pub urls: BTreeMap<String, String>,
}

impl OwnerMap {
    /// Whether the map was read at the commits that `lock` locks.
    pub fn read_at(&self, lock: &Lock) -> bool {
        self.rows == single_rows(lock)
    }
}

/// The repositories of the vendors at the commits of the lock that is
/// replaced (`old`) and of the lock that is written (`new`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owners {
    pub old: OwnerMap,
    pub new: OwnerMap,
}

/// The vendor rows of `lock` locked at one commit, as `(id, url, commit)`,
/// sorted.
pub fn single_rows(lock: &Lock) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = lock
        .vendors
        .iter()
        .filter(|v| v.branch.is_none())
        .map(|v| (v.id.clone(), v.url.clone(), v.commit.clone()))
        .collect();
    rows.sort();
    rows
}

/// Whether a plugin row's commit is on the main branch of its vendor's
/// URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SourceCheck {
    /// The commit is on the main branch of `url`.
    OnMain { url: String },
    /// The commit is not on the main branch of `url`, or that could not be
    /// checked (`reason`).
    NotOnMain {
        url: String,
        commit: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl RowFlags {
    pub fn is_empty(&self) -> bool {
        self.source.is_none() && self.widens.is_empty() && self.narrows.is_empty()
    }

    /// Whether a flag needs a confirmation.
    pub fn unconfirmed(&self) -> bool {
        matches!(self.source, Some(SourceCheck::NotOnMain { .. })) || !self.widens.is_empty()
    }

    /// The notes of the flags, for the row of the table and its line.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        match &self.source {
            Some(SourceCheck::OnMain { url }) => notes.push(format!("on {} main", shown(url))),
            Some(SourceCheck::NotOnMain { url, .. }) => {
                notes.push(format!("not on {} main", shown(url)));
            }
            None => {}
        }
        if !self.widens.is_empty() {
            notes.push(format!("now acts on {}", self.widens.join(", ")));
        }
        if !self.narrows.is_empty() {
            notes.push(format!("no longer acts on {}", self.narrows.join(", ")));
        }
        notes
    }

    /// What each flag that needs a confirmation says.
    fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(SourceCheck::NotOnMain {
            url,
            commit,
            reason,
        }) = &self.source
        {
            let mut problem = format!(
                "commit {} is not on the main branch of {} (or could not be checked); its network \
                 or host plugins would run code that the trusted URL does not have",
                display_url(commit),
                shown(url)
            );
            if let Some(reason) = reason {
                problem.push_str(&format!(" (the check: {})", display_url(reason)));
            }
            problems.push(problem);
        }
        if !self.widens.is_empty() {
            problems.push(format!(
                "the plugin would now act on {} of another repository, which {LOCK_FILE} did not record for it: its hooks would see or select their features, or its keys select them",
                self.widens.join(", ")
            ));
        }
        problems
    }
}

fn shown(url: &str) -> String {
    normalize(url).unwrap_or_else(|reason| format!("\"{}\" ({reason})", display_url(url)))
}

impl DiffRow {
    /// `lunar.lock vendor lunar (github.com/org/vendor)`.
    fn subject(&self) -> String {
        format!(
            "{LOCK_FILE} {} {} ({})",
            self.kind,
            display_url(&self.id),
            shown(&self.url)
        )
    }

    fn commits(&self) -> String {
        let short = |commit: &Option<String>| {
            commit
                .as_deref()
                .map_or("-".to_string(), |c| c[..c.len().min(7)].to_string())
        };
        match self.change {
            Change::Added => format!("-> {}", short(&self.new_commit)),
            Change::Removed => format!("{} ->", short(&self.old_commit)),
            Change::Unchanged => format!("= {}", short(&self.new_commit)),
            Change::CommitChanged
            | Change::RefChanged
            | Change::UrlChanged
            | Change::PathChanged
            | Change::PermissionChanged => {
                format!("{} -> {}", short(&self.old_commit), short(&self.new_commit))
            }
        }
    }

    fn marker(&self) -> char {
        match self.change {
            Change::Added => '+',
            Change::Removed => '-',
            Change::Unchanged => '!',
            Change::CommitChanged
            | Change::RefChanged
            | Change::UrlChanged
            | Change::PathChanged
            | Change::PermissionChanged => '~',
        }
    }

    /// A plugin's permission, with `not isolated` for host and the
    /// permission it had: `network (upgrade from sandbox)`; `-` for other
    /// rows.
    fn permission_cell(&self) -> String {
        let Some(permission) = self.permission else {
            return "-".to_string();
        };
        match self.old_permission {
            Some(old) if old < permission => {
                format!("{} (upgrade from {old})", permission.shown())
            }
            Some(old) => format!("{} (was {old})", permission.shown()),
            None => permission.shown().to_string(),
        }
    }

    fn note(&self) -> String {
        let mut notes = Vec::new();
        if let (Change::UrlChanged, Some(old)) = (self.change, &self.old_url) {
            notes.push(format!("url was {}", display_url(old)));
        }
        if let (Change::RefChanged, Some(old), Some(new)) =
            (self.change, &self.old_ref, &self.new_ref)
        {
            notes.push(format!("ref {} -> {}", display_url(old), display_url(new)));
        }
        if let (Change::PathChanged, Some(old), Some(new)) =
            (self.change, &self.old_ref, &self.new_ref)
        {
            notes.push(format!("path {} -> {}", display_url(old), display_url(new)));
        }
        if self.new_source {
            notes.push("new source".to_string());
        }
        if self.kind == "tool" {
            notes.push(
                "this repository becomes the lunar that runs every command of this project"
                    .to_string(),
            );
        }
        if let Some(level) = self.raises {
            notes.push(format!("needs plugins = \"{level}\" in {TRUST_FILE}"));
        }
        if self.features {
            notes.push(format!(
                "{PUTS_CODE}: needs features = true in {TRUST_FILE}"
            ));
        }
        notes.join(", ")
    }

    /// Whether this run checked the row's commit on the main branch of
    /// the URL the row locks it from.
    fn checked_on_main(&self) -> bool {
        matches!(&self.flags.source, Some(SourceCheck::OnMain { url }) if *url == self.url)
    }

    /// Whether the change needs a confirmation: a new source, a plugin
    /// permission over its repository's level, a repository with features
    /// whose URL has no `features = true`, or a flag that needs one.
    fn unconfirmed(&self) -> bool {
        self.new_source || self.raises.is_some() || self.features || self.flags.unconfirmed()
    }

    /// [`DiffRow::note`] and the notes of the flags.
    fn notes(&self) -> String {
        let note = self.note();
        std::iter::once(note)
            .filter(|note| !note.is_empty())
            .chain(self.flags.notes())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The one-line note printed when the change goes ahead unconfirmed.
    fn line(&self) -> String {
        let what = match self.change {
            Change::Added => format!("added at {}", self.commits().trim_start_matches("-> ")),
            Change::Removed => "removed".to_string(),
            Change::Unchanged => {
                format!("unchanged at {}", self.commits().trim_start_matches("= "))
            }
            Change::CommitChanged => format!("commit {}", self.commits()),
            Change::RefChanged | Change::UrlChanged | Change::PathChanged => {
                format!("{}, commit {}", self.note(), self.commits())
            }
            Change::PermissionChanged => format!(
                "permission {}, commit {}",
                self.permission_cell(),
                self.commits()
            ),
        };
        let line = match (self.permission, self.change) {
            (Some(_), Change::PermissionChanged) | (None, _) => {
                format!("{}: {what}", self.subject())
            }
            (Some(_), _) => format!(
                "{}: {what}, permission {}",
                self.subject(),
                self.permission_cell()
            ),
        };
        std::iter::once(line)
            .chain(self.flags.notes())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The trust-relevant changes between two locks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LockDiff {
    pub rows: Vec<DiffRow>,
}

/// The URLs of the project's own source descriptions, by source ID, for
/// [`LockDiff::between`]: `sources/<id>.toml` of the project root. An
/// entry with no URLs is a file that does not parse.
pub type ProjectSources = BTreeMap<String, Vec<String>>;

/// The URLs of `root/sources/<id>.toml` for each `id`, when the file
/// exists.
pub fn project_sources<'a>(root: &Path, ids: impl Iterator<Item = &'a str>) -> ProjectSources {
    let mut out = ProjectSources::new();
    for id in ids {
        let path = root.join("sources").join(format!("{id}.toml"));
        if !path.is_file() {
            continue;
        }
        let urls = fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str::<Source>(&text).ok())
            .map(|source| {
                source_urls(&source)
                    .into_iter()
                    .map(|(_, url)| url.to_string())
                    .collect()
            })
            .unwrap_or_default();
        out.insert(id.to_string(), urls);
    }
    out
}

struct Entry {
    id: String,
    url: String,
    /// Further URLs the entry depends on (the other URLs of a source).
    urls: Vec<String>,
    /// The locked ref, when the entry's key does not include it already.
    reference: String,
    commit: String,
    from: String,
}

impl LockDiff {
    /// Compares the URL-bearing entries of `old` and `new` that are not
    /// lunar's defaults in their role: `vendor` and `external` by ID,
    /// `devices` by normalized URL, the
    /// `source` pins of the project's own sources (`sources`) by ID and
    /// ref, `toolchain` by component, ref, subdir and repository, and
    /// `[ak3]`. An `external`, `devices` or `[ak3]` entry locked for
    /// another ref is a change even at the same commit.
    pub fn between(old: &Lock, new: &Lock, trust: &Trust, sources: &ProjectSources) -> Self {
        Self::between_flagged(old, new, trust, sources, &PluginFlags::new())
    }

    /// [`LockDiff::between`] with the flags that `lunar vendor lock` found
    /// for the plugin rows of `new` ([`plugin_rows`]).
    pub fn between_flagged(
        old: &Lock,
        new: &Lock,
        trust: &Trust,
        sources: &ProjectSources,
        flags: &PluginFlags,
    ) -> Self {
        Self::between_with(old, new, trust, sources, &LockFlags::from(flags.clone()))
    }

    /// [`LockDiff::between`] with what `lunar vendor lock` found for the
    /// plugin rows and the rows of repositories with features of `new`
    /// ([`plugin_rows`], [`feature_rows`]).
    pub fn between_with(
        old: &Lock,
        new: &Lock,
        trust: &Trust,
        sources: &ProjectSources,
        flags: &LockFlags,
    ) -> Self {
        let mut rows = Vec::new();
        let mut entries =
            |kind: &'static str, old: BTreeMap<String, Entry>, new: BTreeMap<String, Entry>| {
                let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
                for key in keys {
                    let (entry, change, previous) = match (old.get(key), new.get(key)) {
                        (None, Some(n)) => (n, Change::Added, None),
                        (Some(o), None) => (o, Change::Removed, None),
                        (Some(o), Some(n)) if o.url != n.url => (n, Change::UrlChanged, Some(o)),
                        (Some(o), Some(n)) if o.reference != n.reference => {
                            (n, Change::RefChanged, Some(o))
                        }
                        (Some(o), Some(n)) if o.commit != n.commit || o.urls != n.urls => {
                            (n, Change::CommitChanged, Some(o))
                        }
                        _ => continue,
                    };
                    if is_default(kind, &entry.url) && entry.urls.is_empty() {
                        continue;
                    }
                    let removed = change == Change::Removed;
                    let untrusted: Vec<String> = if removed {
                        Vec::new()
                    } else {
                        std::iter::once(&entry.url)
                            .chain(&entry.urls)
                            .filter(|url| !is_default(kind, url) && !trust.is_trusted(url))
                            .map(|url| shown(url))
                            .collect()
                    };
                    rows.push(DiffRow {
                        kind,
                        id: entry.id.clone(),
                        change,
                        url: entry.url.clone(),
                        old_url: previous
                            .filter(|_| change == Change::UrlChanged)
                            .map(|o| o.url.clone()),
                        old_commit: if removed {
                            Some(entry.commit.clone())
                        } else {
                            previous.map(|o| o.commit.clone())
                        },
                        new_commit: (!removed).then(|| entry.commit.clone()),
                        old_ref: previous
                            .filter(|_| change == Change::RefChanged)
                            .map(|o| o.reference.clone()),
                        new_ref: (change == Change::RefChanged).then(|| entry.reference.clone()),
                        from: entry.from.clone(),
                        new_source: !untrusted.is_empty(),
                        path: None,
                        permission: None,
                        old_permission: None,
                        raises: None,
                        features: false,
                        flags: RowFlags::default(),
                        untrusted,
                    });
                }
            };
        let project = FROM_PROJECT.to_string();
        let simple =
            |key: String, id: &str, url: &str, reference: &str, commit: &str, from: &str| {
                (
                    key,
                    Entry {
                        id: id.to_string(),
                        url: url.to_string(),
                        urls: Vec::new(),
                        reference: reference.to_string(),
                        commit: commit.to_string(),
                        from: from.to_string(),
                    },
                )
            };
        let vendors = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.vendors
                .iter()
                // A vendor locked per KMI branch is one entry per branch
                // (`qcom@android14-6.1`), with its ref; the lunar vendor's
                // entry has no ref.
                .map(|v| {
                    let name = super::lock::vendor_name(v);
                    let reference = v.reference.as_deref().unwrap_or_default();
                    simple(name.clone(), &name, &v.url, reference, &v.commit, &v.from)
                })
                .collect()
        };
        entries("vendor", vendors(old), vendors(new));
        let externals = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.externals
                .iter()
                .map(|e| {
                    simple(
                        e.id.clone(),
                        &e.id,
                        &e.url,
                        &e.reference,
                        &e.commit,
                        &e.from,
                    )
                })
                .collect()
        };
        entries("external", externals(old), externals(new));
        let devices = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.devices
                .iter()
                .map(|d| {
                    let id = normalize(&d.url).unwrap_or_else(|_| d.url.clone());
                    simple(id.clone(), &id, &d.url, &d.reference, &d.commit, &d.from)
                })
                .collect()
        };
        entries("devices", devices(old), devices(new));
        let source_pins = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.sources
                .iter()
                .filter_map(|s| {
                    let urls = sources.get(&s.id)?;
                    let id = format!("{} {}", s.id, s.reference);
                    let (url, rest) = match urls.split_first() {
                        Some((url, rest)) => (url.clone(), rest.to_vec()),
                        // A file that does not parse: no URL can be trusted.
                        None => (format!("sources/{}.toml", s.id), Vec::new()),
                    };
                    Some((
                        id.clone(),
                        Entry {
                            id,
                            url,
                            urls: rest,
                            // The key holds the ref.
                            reference: String::new(),
                            commit: s.commit.clone(),
                            from: project.clone(),
                        },
                    ))
                })
                .collect()
        };
        entries("source", source_pins(old), source_pins(new));
        let toolchains = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.toolchains
                .iter()
                .map(|t| {
                    let key = format!("{} {} {} {}", t.component, t.reference, t.subdir, t.repo);
                    // The key holds the ref.
                    simple(key, &t.component, &t.repo, "", &t.commit, &project)
                })
                .collect()
        };
        entries("toolchain", toolchains(old), toolchains(new));
        let ak3 = |lock: &Lock| -> BTreeMap<String, Entry> {
            lock.ak3
                .iter()
                .map(|a| {
                    simple(
                        "ak3".to_string(),
                        "ak3",
                        &a.repo,
                        &a.reference,
                        &a.commit,
                        &project,
                    )
                })
                .collect()
        };
        entries("ak3", ak3(old), ak3(new));
        feature_rows(&mut rows, new, trust, &flags.features);
        rows.extend(plugin_rows(old, new, trust, flags));
        rows.extend(tool_row(old, new, trust));
        Self { rows }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The `plugins` level that each repository's trust.toml entry needs
    /// for the plugins over it, by normalized URL.
    pub fn raises(&self) -> BTreeMap<String, PluginLevel> {
        let mut levels: BTreeMap<String, PluginLevel> = BTreeMap::new();
        for row in &self.rows {
            if let (Some(level), Ok(url)) = (row.raises, normalize(&row.url)) {
                let entry = levels.entry(url).or_default();
                *entry = (*entry).max(level);
            }
        }
        levels
    }

    /// The normalized URLs of the repositories with features that need
    /// `features = true` in trust.toml, each once.
    pub fn features(&self) -> BTreeSet<String> {
        self.rows
            .iter()
            .filter(|row| row.features)
            .filter_map(|row| normalize(&row.url).ok())
            .collect()
    }

    /// The normalized URLs that are not in trust.toml, each once.
    pub fn untrusted(&self) -> Vec<String> {
        self.rows
            .iter()
            .flat_map(|row| row.untrusted.iter().cloned())
            .filter(|url| parse_normalized(url).is_ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The table shown before asking: one row per change with its kind,
    /// ID and normalized URL, the URL as written, the commits (7
    /// characters), the declarer and notes.
    pub fn table(&self) -> String {
        let header = [
            "KIND".to_string(),
            "SOURCE".to_string(),
            "URL".to_string(),
            "COMMIT".to_string(),
            "FROM".to_string(),
            "PERMISSION".to_string(),
            String::new(),
        ];
        let rows: Vec<(char, [String; 7])> = self
            .rows
            .iter()
            .map(|row| {
                let source = match &row.path {
                    Some(path) => format!(
                        "{} ({}: {})",
                        display_url(&row.id),
                        shown(&row.url),
                        display_url(path)
                    ),
                    None => format!("{} {}", display_url(&row.id), shown(&row.url)),
                };
                (
                    row.marker(),
                    [
                        row.kind.to_string(),
                        source,
                        display_url(&row.url),
                        row.commits(),
                        display_url(&row.from),
                        row.permission_cell(),
                        row.notes(),
                    ],
                )
            })
            .collect();
        let mut widths = [0usize; 7];
        for cells in std::iter::once(&header).chain(rows.iter().map(|(_, cells)| cells)) {
            for (width, cell) in widths.iter_mut().zip(cells) {
                *width = (*width).max(cell.chars().count());
            }
        }
        let render = |marker: char, cells: &[String; 7]| {
            let mut line = format!("{marker} ");
            for (i, (cell, width)) in cells.iter().zip(widths).enumerate() {
                if i + 1 == cells.len() {
                    line.push_str(cell);
                } else {
                    line.push_str(&format!("{cell:<width$}  "));
                }
            }
            format!("{}\n", line.trim_end())
        };
        let mut out = format!("{LOCK_FILE} changes these sources:\n");
        out.push_str(&render(' ', &header));
        for (marker, cells) in &rows {
            out.push_str(&render(*marker, cells));
        }
        // What the permissions that stay in the lock give.
        out.push_str(&level_notes(
            self.rows
                .iter()
                .filter(|row| row.change != Change::Removed)
                .filter_map(|row| row.permission.map(Permission::level)),
        ));
        // What a repository with features does, once for each URL.
        for url in self.features() {
            out.push_str(&format!("{url} {PUTS_CODE}\n"));
        }
        out
    }
}

/// Marks the vendor rows of repositories with features (`features`, by
/// row name, with what was checked of their commits) among `rows`, the
/// vendor rows of the change to `new`: each whose URL has no
/// `features = true` in `trust` needs a confirmation that adds it
/// ([`DiffRow::features`]), whatever else changed in the row. That holds
/// for every such row of `new`: one that does not change is a row too
/// ([`Change::Unchanged`]), so that a write never carries a repository
/// that puts code into the kernel build forward without the flag. The
/// flags go on the rows beside their one change.
fn feature_rows(
    rows: &mut Vec<DiffRow>,
    new: &Lock,
    trust: &Trust,
    features: &BTreeMap<String, RowFlags>,
) {
    for vendor in &new.vendors {
        let name = super::lock::vendor_name(vendor);
        let Some(flags) = features.get(&name) else {
            continue;
        };
        let missing = !trust.has_features(&vendor.url);
        match rows
            .iter_mut()
            .find(|row| row.kind == "vendor" && row.id == name && row.change != Change::Removed)
        {
            Some(row) => {
                row.features = missing;
                row.flags = flags.clone();
            }
            None if missing => {
                let untrusted = if trust.is_trusted(&vendor.url) {
                    Vec::new()
                } else {
                    vec![shown(&vendor.url)]
                };
                rows.push(DiffRow {
                    kind: "vendor",
                    id: name,
                    change: Change::Unchanged,
                    url: vendor.url.clone(),
                    old_url: None,
                    old_commit: Some(vendor.commit.clone()),
                    new_commit: Some(vendor.commit.clone()),
                    old_ref: None,
                    new_ref: None,
                    from: vendor.from.clone(),
                    new_source: !untrusted.is_empty(),
                    path: None,
                    permission: None,
                    old_permission: None,
                    raises: None,
                    features: true,
                    flags: flags.clone(),
                    untrusted,
                });
            }
            None => {}
        }
    }
}

/// The changes of the `plugin` table, by name: the repository of a plugin
/// is the URL of the vendor that declares it, and a
/// permission over the
/// `plugins` level of that repository's trust.toml entry (or without an
/// entry) needs a confirmation that raises the level. That holds for every
/// plugin of `new`: an entry that does not change but is over its level
/// is a row too ([`Change::Unchanged`]), so a write never carries one
/// forward unconfirmed. The `flags` of a plugin of `new` go on its row
/// beside its one change, and one that needs a confirmation makes a row
/// even of a plugin that did not change.
fn plugin_rows(old: &Lock, new: &Lock, trust: &Trust, lock_flags: &LockFlags) -> Vec<DiffRow> {
    let flags = &lock_flags.plugins;
    let by_name = |lock: &Lock| -> BTreeMap<String, (LockedPlugin, String)> {
        lock.plugins
            .iter()
            .map(|p| {
                let url = plugin_url(lock, &p.from).unwrap_or_default();
                (p.name.clone(), (p.clone(), url))
            })
            .collect()
    };
    let (before, after) = (by_name(old), by_name(new));
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let evidence = Evidence::of(old, new, lock_flags.owners.as_ref());
    let mut rows = Vec::new();
    for name in names {
        let (o, n) = (before.get(name), after.get(name));
        let mut row_flags = n.and_then(|_| flags.get(name).cloned()).unwrap_or_default();
        if let Some((b, b_url)) = n {
            let (widens, narrows) = scope_flags(o, b, b_url, &evidence);
            row_flags.widens = widens;
            row_flags.narrows = narrows;
        }
        let change = match (o, n) {
            (None, Some(_)) => Change::Added,
            (Some(_), None) => Change::Removed,
            (Some((a, a_url)), Some((b, b_url))) if a.from != b.from || a_url != b_url => {
                Change::UrlChanged
            }
            (Some((a, _)), Some((b, _))) if a.path != b.path => Change::PathChanged,
            (Some((a, _)), Some((b, _))) if a.permission != b.permission => {
                Change::PermissionChanged
            }
            (Some((a, _)), Some((b, _))) if a.commit != b.commit => Change::CommitChanged,
            (Some(_), Some((b, url))) if b.permission.level() > plugin_cap(trust, url) => {
                Change::Unchanged
            }
            (Some(_), Some(_)) if row_flags.unconfirmed() || !row_flags.narrows.is_empty() => {
                Change::Unchanged
            }
            _ => continue,
        };
        let removed = change == Change::Removed;
        let Some((entry, url)) = n.or(o) else {
            continue;
        };
        let untrusted = if removed || trust.is_trusted(url) {
            Vec::new()
        } else {
            vec![shown(url)]
        };
        let cap = plugin_cap(trust, url);
        let level = entry.permission.level();
        rows.push(DiffRow {
            kind: "plugin",
            id: name.clone(),
            change,
            url: url.clone(),
            old_url: o
                .filter(|_| change == Change::UrlChanged)
                .map(|(_, url)| url.clone()),
            old_commit: o.map(|(p, _)| p.commit.clone()),
            new_commit: n.map(|(p, _)| p.commit.clone()),
            old_ref: o
                .filter(|_| change == Change::PathChanged)
                .map(|(p, _)| p.path.clone()),
            new_ref: n
                .filter(|_| change == Change::PathChanged)
                .map(|(p, _)| p.path.clone()),
            from: entry.from.clone(),
            new_source: !untrusted.is_empty(),
            path: Some(entry.path.clone()),
            permission: Some(entry.permission),
            old_permission: o
                .zip(n)
                .filter(|((a, _), (b, _))| a.permission != b.permission)
                .map(|((a, _), _)| a.permission),
            raises: (!removed && level > cap).then_some(level),
            features: false,
            flags: row_flags,
            untrusted,
        });
    }
    rows
}

/// What an old `scope` of a plugin row is judged by: which vendor
/// belongs to which repository at the commits of the old lock and of the
/// new one.
enum Evidence<'a> {
    /// Both read at the commits of the locks ([`Owners`]).
    Owners(&'a Owners),
    /// Not read, but every vendor row locked at one commit is the same in
    /// both locks: no vendor can have moved to another repository.
    Unchanged,
    /// Nothing shows that a vendor stayed in its repository.
    None,
}

impl<'a> Evidence<'a> {
    fn of(old: &Lock, new: &Lock, owners: Option<&'a Owners>) -> Self {
        match owners {
            Some(owners) if owners.old.read_at(old) && owners.new.read_at(new) => {
                Evidence::Owners(owners)
            }
            // Read at other commits than these locks have: no evidence.
            Some(_) => Evidence::None,
            None if single_rows(old) == single_rows(new) => Evidence::Unchanged,
            None => Evidence::None,
        }
    }

    /// Whether the approval of vendor `id` in the old lock still holds:
    /// it belongs to a repository of one URL at both commits.
    fn keeps(&self, id: &str) -> bool {
        match self {
            Evidence::Owners(owners) => owners
                .old
                .urls
                .get(id)
                .is_some_and(|url| owners.new.urls.get(id) == Some(url)),
            Evidence::Unchanged => true,
            Evidence::None => false,
        }
    }
}

/// How the scope of the plugin row `new` (from the vendor URL `new_url`)
/// changes against the row `old` of the lock it replaces: the vendors of
/// other repositories that it now acts on and the old lock did not
/// approve for it (`widens`), and those the old lock recorded and it no
/// longer acts on (`narrows`). The old row's scope counts only for the
/// same source (the same `from` and the same vendor URL), and of it only
/// the vendors that `evidence` shows in a repository of the same URL at
/// the old commits and the new ones: a vendor that moved to another
/// repository, a repository whose URL changed and an old commit that
/// cannot be read approve nothing. The rest of the new scope widens.
fn scope_flags(
    old: Option<&(LockedPlugin, String)>,
    new: &LockedPlugin,
    new_url: &str,
    evidence: &Evidence,
) -> (Vec<String>, Vec<String>) {
    let recorded: &[String] = match old {
        Some((o, o_url)) if !new_url.is_empty() && o.from == new.from && o_url == new_url => {
            &o.scope
        }
        _ => &[],
    };
    let widens = new
        .scope
        .iter()
        .filter(|id| !(recorded.contains(id) && evidence.keeps(id)))
        .cloned()
        .collect();
    let narrows = recorded
        .iter()
        .filter(|id| !new.scope.contains(id))
        .cloned()
        .collect();
    (widens, narrows)
}

/// The change of `[lunar]` when the lunar it pins comes from a build
/// repository other than lunar's own: `lunar tool install` builds and runs
/// that repository on the host, so its trust.toml entry needs
/// `plugins = "host"`. Like a plugin, a pin that stays as it is but whose
/// repository is under that level is a row too ([`Change::Unchanged`]).
/// A removed pin is no row: nothing is built from it.
fn tool_row(old: &Lock, new: &Lock, trust: &Trust) -> Option<DiffRow> {
    let n = new.lunar.as_ref()?;
    let url = n.url();
    if is_default("tool", url) {
        return None;
    }
    let o = old.lunar.as_ref();
    let level = Permission::Host.level();
    let cap = plugin_cap(trust, url);
    let change = match o {
        None => Change::Added,
        Some(o) if o.url() != url => Change::UrlChanged,
        Some(o) if o.commit != n.commit => Change::CommitChanged,
        Some(_) if level > cap => Change::Unchanged,
        Some(_) => return None,
    };
    let untrusted = if trust.is_trusted(url) {
        Vec::new()
    } else {
        vec![shown(url)]
    };
    Some(DiffRow {
        kind: "tool",
        id: "lunar".to_string(),
        change,
        url: url.to_string(),
        old_url: o
            .filter(|_| change == Change::UrlChanged)
            .map(|o| o.url().to_string()),
        old_commit: o.map(|o| o.commit.clone()),
        new_commit: Some(n.commit.clone()),
        old_ref: None,
        new_ref: None,
        from: FROM_PROJECT.to_string(),
        new_source: !untrusted.is_empty(),
        path: None,
        permission: Some(Permission::Host),
        old_permission: None,
        raises: (level > cap).then_some(level),
        features: false,
        flags: RowFlags::default(),
        untrusted,
    })
}

/// The `plugins` level of the trust.toml entry of `url` (`none` without
/// an entry).
pub fn plugin_cap(trust: &Trust, url: &str) -> PluginLevel {
    normalize(url)
        .ok()
        .and_then(|url| trust.entry(&url))
        .map(|entry| entry.plugins)
        .unwrap_or_default()
}

/// Asks once on the terminal.
pub trait Confirmer: Send + Sync {
    /// Shows `shown`, asks `question`; `true` for yes.
    fn ask(&self, shown: &str, question: &str) -> bool;
}

static CONFIRMER: Mutex<Option<Arc<dyn Confirmer>>> = Mutex::new(None);

/// Installs the confirmer that [`Lock::save`] and `lunar trust init` ask;
/// the CLI installs one only when it runs in a terminal without `--json`.
pub fn set_confirmer(confirmer: Arc<dyn Confirmer>) {
    *CONFIRMER.lock().unwrap_or_else(|err| err.into_inner()) = Some(confirmer);
}

/// The confirmer [`set_confirmer`] installed; `None` without a terminal.
pub fn confirmer() -> Option<Arc<dyn Confirmer>> {
    CONFIRMER
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone()
}

/// Decides whether `new` may replace `old` in the lock of the project at
/// `root`: without trust-relevant changes it may. With a confirmer, the
/// changes are shown and confirmed once, and a confirmation adds the new
/// sources to trust.toml. Without one, a change to a source that is not in
/// trust.toml is refused (`trust.unconfirmed`); commit changes of trusted
/// sources go ahead, each printed as a note.
/// A flag of `flags` that needs a confirmation ([`RowFlags::unconfirmed`])
/// is refused without a confirmer like a new source, and asked with one;
/// a yes adds nothing to trust.toml for it. A row of a repository with
/// features (`flags.features`) whose URL has no `features = true` is
/// refused without a confirmer, with the `lunar trust add <url>
/// --features` command, and asked with one: the terminal is told that the
/// URL puts code into the kernel build. Only a row whose commit this run
/// checked on the main branch of its URL (`source` of its flags) can be
/// confirmed; any other is refused without asking.
///
/// The new sources and plugin levels are written to trust.toml here,
/// before the lock (a lock that is then not written leaves sources that
/// nothing uses yet). `features = true` is not: a yes returns the URLs
/// that get it, which the caller adds once the lock is in place
/// ([`add_features_confirmed`]), so that a lock that fails to be written
/// never leaves the flag over commits that were not checked. A
/// trust.toml that changed while the terminal was asked is not written
/// over (an entry removed meanwhile would come back): the command stops
/// and is run again.
pub fn guard(
    root: &Path,
    old: &Lock,
    new: &Lock,
    confirmer: Option<&dyn Confirmer>,
    flags: &LockFlags,
) -> Result<BTreeSet<String>> {
    // Read before it is parsed: a change after this read is caught.
    let loaded = fs::read(Trust::path(root)).ok();
    let mut trust = Trust::load(root)?;
    let ids = old
        .sources
        .iter()
        .chain(&new.sources)
        .map(|s| s.id.as_str());
    let sources = project_sources(root, ids);
    let diff = LockDiff::between_with(old, new, &trust, &sources, flags);
    if diff.is_empty() {
        return Ok(BTreeSet::new());
    }
    let untrusted = diff.untrusted();
    let raises = diff.raises();
    let features = diff.features();
    let Some(confirmer) = confirmer else {
        if let Some(first) = diff.rows.iter().find(|row| row.unconfirmed()) {
            return Err(unconfirmed(&diff, first, &untrusted, &raises, &features).into());
        }
        for row in &diff.rows {
            crate::infra::progress::note(&row.line());
        }
        return Ok(BTreeSet::new());
    };
    // `features = true` is given only for commits that this run checked on
    // the main branch of the URL they are locked from.
    if let Some(row) = diff
        .rows
        .iter()
        .find(|row| row.features && !row.checked_on_main())
    {
        return Err(features_unchecked(row).into());
    }
    let mut adds = Vec::new();
    if !raises.is_empty() {
        adds.push("the new sources and plugin levels");
    } else if !untrusted.is_empty() {
        adds.push("the new sources");
    }
    if !features.is_empty() {
        adds.push("features = true");
    }
    let question = if adds.is_empty() {
        format!("Write {LOCK_FILE}? [y/N] ")
    } else {
        format!(
            "Write {LOCK_FILE} and add {} to {TRUST_FILE}? [y/N] ",
            adds.join(" and ")
        )
    };
    // A source whose URL is not accepted cannot be trusted by a yes.
    let unacceptable = diff.rows.iter().find(|row| {
        row.untrusted
            .iter()
            .any(|url| parse_normalized(url).is_err())
    });
    if let Some(row) = unacceptable {
        return Err(unconfirmed(&diff, row, &untrusted, &raises, &features).into());
    }
    if !confirmer.ask(&diff.table(), &question) {
        return Err(declined_with(LOCK_FILE, &untrusted, &raises, &features).into());
    }
    if !untrusted.is_empty() || !raises.is_empty() {
        for url in &untrusted {
            trust.add(url, raises.get(url).copied());
        }
        for (url, level) in &raises {
            trust.add(url, Some(*level));
        }
        if fs::read(Trust::path(root)).ok() != loaded {
            return Err(trust_changed().into());
        }
        trust.save(root)?;
    }
    Ok(features)
}

/// `trust.unconfirmed` when trust.toml changed while the trust gate asked:
/// the copy that lunar read is not written back over it.
fn trust_changed() -> ConfigError {
    ConfigError::new(format!(
        "{TRUST_FILE} changed while lunar asked; neither it nor {LOCK_FILE} was written"
    ))
    .with_at(TRUST_FILE.to_string())
    .with_code("trust.unconfirmed")
    .with_why(format!(
        "a yes adds the sources it showed to {TRUST_FILE} as lunar read it before it asked; \
         writing that copy now would undo the change, and bring back an entry that was removed"
    ))
    .with_hint("run the command again: it reads trust.toml anew and asks again")
    .with_next(crate::infra::error::invocation_or(|| {
        "lunar vendor lock".to_string()
    }))
}

/// Whether trust.toml of the project at `root` lacks `features = true` for
/// the URL of a row of `lock` that `flags` marks as a repository with
/// features: the trust gate then has something to ask even when the lock
/// stays as it is.
pub fn lacks_features(root: &Path, lock: &Lock, flags: &LockFlags) -> Result<bool> {
    if flags.features.is_empty() {
        return Ok(false);
    }
    let trust = Trust::load(root)?;
    Ok(lock.vendors.iter().any(|vendor| {
        flags
            .features
            .contains_key(&super::lock::vendor_name(vendor))
            && !trust.has_features(&vendor.url)
    }))
}

/// Adds `features = true` for the normalized URLs `urls`, which the trust
/// gate confirmed ([`guard`]) for the rows of `checked`, to trust.toml as
/// it is now on disk: read again, since it may have changed while the
/// terminal was asked. An entry that is no longer there is not brought
/// back: a note says so. Right before trust.toml is written, lunar.lock
/// must still lock the rows of `checked` at each URL
/// ([`features_still_locked`]).
pub fn add_features_confirmed(root: &Path, urls: &BTreeSet<String>, checked: &Lock) -> Result<()> {
    if urls.is_empty() {
        return Ok(());
    }
    let mut trust = Trust::load(root)?;
    let mut changed = false;
    for url in urls {
        if trust.entry(url).is_none() {
            crate::infra::progress::note(&format!(
                "{url} left {TRUST_FILE} while lunar asked, so features = true was not added for \
                 it; add it with `{}`",
                add_command_for(url, None, true)
            ));
            continue;
        }
        changed |= trust.add_features(url) != Added::Unchanged;
    }
    if changed {
        features_still_locked(
            root,
            checked,
            urls,
            &format!("features = true was not added to {TRUST_FILE}"),
            crate::infra::error::invocation_or(|| "lunar vendor lock".to_string()),
        )?;
        trust.save(root)?;
    }
    Ok(())
}

/// Right before `features = true` is written for the normalized URLs
/// `urls`: lunar.lock, read again, must lock at each URL the rows of
/// vendors locked at one commit that `checked` locks there (whose commits
/// were checked on the main branch of the URL), and no others; another
/// command or a hand edit may have changed it while lunar checked or
/// asked. `trust.unconfirmed` when it does not: the message ends with
/// `unwritten`, and `next` is `again`, the command to run again.
pub fn features_still_locked(
    root: &Path,
    checked: &Lock,
    urls: &BTreeSet<String>,
    unwritten: &str,
    again: String,
) -> Result<()> {
    let now = Lock::load(root)?;
    let Some(url) = urls
        .iter()
        .find(|url| !now.rows_at(url).eq(checked.rows_at(url)))
    else {
        return Ok(());
    };
    Err(ConfigError::new(format!(
        "{LOCK_FILE} changed while lunar checked the commits it locks from {url} or asked about \
         them, so {unwritten}"
    ))
    .with_at(LOCK_FILE.to_string())
    .with_code("trust.unconfirmed")
    .with_why(format!(
        "features = true is added only while {LOCK_FILE} locks the commits that were checked on \
         the main branch of the URL"
    ))
    .with_hint("run the command again: it checks the commits that lunar.lock locks now")
    .with_next(again)
    .into())
}

/// lunar.lock was written, but the `features = true` that the trust gate
/// confirmed for `urls` could not be added to trust.toml (`cause`): the
/// repositories are refused where they are read until it is.
#[derive(Debug)]
pub struct FeaturesNotWritten {
    /// The normalized URLs that still lack `features = true`.
    pub urls: BTreeSet<String>,
    pub cause: anyhow::Error,
}

impl FeaturesNotWritten {
    /// The commands that add the flag: each checks the locked commits on
    /// the main branch of its URL again.
    pub fn commands(&self) -> Vec<String> {
        self.urls
            .iter()
            .map(|url| add_command_for(url, None, true))
            .collect()
    }
}

impl fmt::Display for FeaturesNotWritten {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{LOCK_FILE} was written, but features = true for {} could not be added to \
             {TRUST_FILE}: {:#}",
            self.urls.iter().cloned().collect::<Vec<_>>().join(", "),
            self.cause
        )
    }
}

impl std::error::Error for FeaturesNotWritten {}

/// `trust.unconfirmed` for the row `row` of a repository with features
/// whose commit this run did not check on the main branch of its URL:
/// `features = true` cannot be confirmed for it.
fn features_unchecked(row: &DiffRow) -> ConfigError {
    let url = normalize(&row.url)
        .unwrap_or_else(|reason| format!("\"{}\" ({reason})", redacted(&row.url)));
    let commit = row.new_commit.as_deref().unwrap_or("-");
    ConfigError::new(format!(
        "{}: commit {commit} of {url} was not checked on the main branch of its URL in this run, \
         so features = true is not added for it ({TRUST_FILE} or {LOCK_FILE} changed while \
         lunar checked the commits)",
        row_at(row)
    ))
    .with_at(row_at(row))
    .with_code("trust.unconfirmed")
    .with_why(format!(
        "features = true is added only for commits of repositories with features that lunar \
         checked on the main branch of their URL before it asked, so that a commit only a local \
         clone has does not reach the kernel build; {LOCK_FILE} was not written"
    ))
    .with_hint("run the command again: it checks the commits anew")
    .with_next(crate::infra::error::invocation_or(|| {
        "lunar vendor lock".to_string()
    }))
}

fn row_at(row: &DiffRow) -> String {
    location(LOCK_FILE, None, Some(&format!("{} {}", row.kind, row.id)))
}

/// The `lunar trust add` commands that confirm `untrusted`, `raises` and
/// `features`.
fn confirm_commands(
    untrusted: &[String],
    raises: &BTreeMap<String, PluginLevel>,
    features: &BTreeSet<String>,
) -> Vec<String> {
    let mut urls: Vec<&String> = untrusted
        .iter()
        .chain(raises.keys())
        .chain(features)
        .collect();
    urls.sort();
    urls.dedup();
    urls.into_iter()
        .map(|url| add_command_for(url, raises.get(url).copied(), features.contains(url)))
        .collect()
}

fn unconfirmed(
    diff: &LockDiff,
    first: &DiffRow,
    untrusted: &[String],
    raises: &BTreeMap<String, PluginLevel>,
    features: &BTreeSet<String>,
) -> ConfigError {
    let mut problems = vec![format!(
        "{LOCK_FILE} was not written: it names sources that are not in {TRUST_FILE}, plugins \
         (or a build repository of lunar) whose permission is over the plugins level of their \
         repository, network or host plugins at a commit that is not on the main branch of \
         their vendor's URL, plugins that would act on vendors of another repository that it \
         did not record for them, or repositories with features whose URL has no \
         features = true in {TRUST_FILE}"
    )];
    let flagged = diff.rows.iter().any(|row| row.flags.unconfirmed());
    for row in diff.rows.iter().filter(|row| row.unconfirmed()) {
        for problem in row.flags.problems() {
            problems.push(format!("{}: {problem}", row_at(row)));
        }
        for url in &row.untrusted {
            let confirm = match parse_normalized(url) {
                Ok(_) => format!(
                    "confirm with `{}`",
                    add_command_for(url, raises.get(url).copied(), features.contains(url))
                ),
                Err(_) => "not an accepted repository URL".to_string(),
            };
            problems.push(format!("{}: {url} ({confirm})", row_at(row)));
        }
        if let (Some(level), true) = (row.raises, row.untrusted.is_empty()) {
            let url = shown(&row.url);
            problems.push(format!(
                "{}: permission {} is over the plugins level of {url} in {TRUST_FILE} (confirm \
                 with `{}`)",
                row_at(row),
                row.permission.map_or("-", Permission::as_str),
                add_command_for(
                    &url,
                    raises.get(&url).copied().or(Some(level)),
                    features.contains(&url)
                )
            ));
        }
        if row.features {
            let url = normalize(&row.url)
                .unwrap_or_else(|reason| format!("\"{}\" ({reason})", redacted(&row.url)));
            let confirm = match parse_normalized(&url) {
                Ok(_) => format!(
                    "confirm with `{}`",
                    add_command_for(&url, raises.get(&url).copied(), true)
                ),
                Err(_) => "not an accepted repository URL".to_string(),
            };
            problems.push(format!(
                "{}: {url} {PUTS_CODE}, and {TRUST_FILE} has no features = true for it ({confirm})",
                row_at(row)
            ));
        }
    }
    let mut err = ConfigError::many(problems)
        .with_at(row_at(first))
        .with_code("trust.unconfirmed")
        .with_why(format!(
            "a new or changed source of {LOCK_FILE} must be in {TRUST_FILE}, a plugin may do no \
             more than the plugins level of its repository's entry, and a repository with \
             features puts code into the kernel build only with features = true in its entry; \
             without a terminal nobody can confirm it"
        ))
        .with_hint(if flagged {
            "check each source and plugin, then confirm it with `lunar trust add <url>` (with \
             `--plugins <level>` for a plugin, `--features` for a repository with features) and \
             run the command again, or run the command in a terminal and answer y; a commit that \
             is not on the main branch of its URL, or a plugin that would act on more vendors of \
             another repository, is confirmed only in a terminal (or by getting the commit onto \
             that main branch first)"
        } else {
            "check each source and plugin, then confirm it with `lunar trust add <url>` (with \
             `--plugins <level>` for a plugin, `--features` for a repository with features) and \
             run the command again, or run the command in a terminal and answer y"
        });
    for command in confirm_commands(untrusted, raises, features) {
        err = err.with_next(command);
    }
    err
}

/// `trust.declined`: the answer to the question before writing `file` was
/// not yes.
pub fn declined(
    file: &str,
    untrusted: &[String],
    raises: &BTreeMap<String, PluginLevel>,
) -> ConfigError {
    declined_with(file, untrusted, raises, &BTreeSet::new())
}

/// [`declined`], whose `next` also confirms `features`.
pub fn declined_with(
    file: &str,
    untrusted: &[String],
    raises: &BTreeMap<String, PluginLevel>,
    features: &BTreeSet<String>,
) -> ConfigError {
    let mut err = ConfigError::new(format!(
        "{file} was not written: the sources were not confirmed"
    ))
    .with_at(location(file, None, None))
    .with_code("trust.declined")
    .with_why(format!(
        "a change to the sources of {file} is written only once it is confirmed"
    ))
    .with_hint("run the command again and answer y once the sources are checked");
    if untrusted.is_empty() && raises.is_empty() && features.is_empty() {
        err = err.with_next("lunar trust list");
    }
    for command in confirm_commands(untrusted, raises, features) {
        err = err.with_next(command);
    }
    err
}

#[cfg(test)]
#[path = "trust_tests.rs"]
mod tests;
