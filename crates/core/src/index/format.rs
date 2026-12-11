// SPDX-License-Identifier: Apache-2.0
//! The three file formats of an index repository: `index.toml`,
//! `vendors/<id>.toml` (written by people) and `derived/<id>.toml`
//! (written by `lunar index bless`). The public contract is
//! `docs/en/spec/index.md`.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::build::feature::ANY_BRANCH;
use crate::build::vendor_manifest::{VendorDep, is_member_dir, is_vendor_id};
use crate::config::{LUNAR_VENDOR, MAX_FEATURE_ID_DEPTH, is_feature_id, is_identifier, trust};
use crate::infra::report::is_bidi_control;
use crate::plugin::Permission;
use crate::plugin::api::Stage;
use crate::plugin::command::SOURCE_NAMES;
use crate::plugin::hook::valid_data_name;
use crate::plugin::{discover, keys, requires};

/// The `schema` of the three files that this lunar reads and writes.
pub const SCHEMA: u32 = 1;

/// The first line of a `derived/<id>.toml`.
pub const DERIVED_HEADER: &str = "# Written by `lunar index bless`; do not edit.\n";

/// The longest tag, `yanked` reason or owner that the index takes.
const MAX_TEXT: usize = 200;

/// `index.toml`: what the index allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexFile {
    pub schema: u32,
    /// The hosts that entry URLs may name (`host` or `host:port`); every
    /// host when the file does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosts: Option<Vec<String>>,
    /// IDs that only URLs below a prefix may take.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved: Vec<Reserved>,
}

/// One entry of `reserved`: an entry whose ID is `prefix` or starts with
/// `<prefix>-` must have a URL that starts with `url`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reserved {
    pub prefix: String,
    pub url: String,
}

/// `vendors/<id>.toml`: one vendor and its releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub schema: u32,
    pub id: String,
    pub url: String,
    /// The contacts responsible for the entry.
    pub owners: Vec<String>,
    /// The releases, oldest first.
    pub releases: Vec<Release>,
}

/// One release of an entry: a git tag of its URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub tag: String,
    /// Why the release should not be used; it stays in the index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yanked: Option<String>,
}

/// `derived/<id>.toml`: what `lunar index bless` read from each release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Derived {
    pub schema: u32,
    pub id: String,
    pub releases: Vec<DerivedRelease>,
}

/// What a vendor holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A repository with features (its root `vendor.toml` has `namespace`).
    Features,
    /// A vendor without features, which holds only plugins.
    Plugins,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Features => "features",
            Kind::Plugins => "plugins",
        }
    }
}

/// One release as its commit has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedRelease {
    pub tag: String,
    /// The commit that the tag pointed to, 40 lower-case hexadecimal digits.
    pub commit: String,
    pub kind: Kind,
    /// `name`, `description` and `license.spdx` of the root `vendor.toml`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub license: String,
    /// `lunar_version` of the root `vendor.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lunar: Option<String>,
    /// The root namespace of a repository with features.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    /// `requires` of the root `vendor.toml`, as written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<VendorDep>,
    /// The public members of a repository with features.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<DerivedMember>,
    /// Whether a feature of a repository with features has Rust sources
    /// (outside its `patches/`); left out when it has none.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rust: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<DerivedPlugin>,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A public member vendor of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedMember {
    pub id: String,
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<VendorDep>,
}

/// What a plugin's `plugin.toml` declares, as far as people choose
/// vendors by it. Trust never comes from here: `lunar vendor lock` reads
/// the locked commit itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedPlugin {
    pub name: String,
    /// The member vendor that lists the plugin; absent for the root
    /// vendor's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// The effective permission: `none` for a plugin without an entry.
    pub permission: Permission,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<Stage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// The profile keys it registers, `<table>.<name>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<requires::Entry>,
}

/// Which kind of entry a plugin starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Bin,
    Exec,
    Cargo,
}

/// Reads `text` as a file of the index with `schema = 1`: the schema
/// first, so that a newer file says so instead of failing on a key.
fn parse_schema<T: DeserializeOwned>(text: &str) -> Result<T, Vec<String>> {
    let table: toml::Table = toml::from_str(text).map_err(|err| vec![one_line(&err)])?;
    match table.get("schema") {
        Some(toml::Value::Integer(n)) if *n == i64::from(SCHEMA) => {}
        Some(toml::Value::Integer(n)) => {
            return Err(vec![format!(
                "unsupported schema {n}; this lunar reads schema {SCHEMA} (a newer lunar may read it)"
            )]);
        }
        Some(_) => return Err(vec!["schema must be an integer".to_string()]),
        None => return Err(vec![format!("missing schema (write schema = {SCHEMA})")]),
    }
    toml::from_str(text).map_err(|err| vec![one_line(&err)])
}

fn one_line(err: &toml::de::Error) -> String {
    err.message().trim_end().replace('\n', " ")
}

impl IndexFile {
    /// Parses and checks `index.toml`; every problem, one message each.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let file: Self = parse_schema(text)?;
        let problems = file.problems();
        if problems.is_empty() {
            Ok(file)
        } else {
            Err(problems)
        }
    }

    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for host in self.hosts.iter().flatten() {
            if !is_authority(host) {
                out.push(format!(
                    "hosts entry {host:?} must be a lower-case host name, with :<port> if it has one"
                ));
            } else if !seen.insert(host.as_str()) {
                out.push(format!("hosts lists {host} more than once"));
            }
        }
        let mut prefixes = BTreeSet::new();
        for reserved in &self.reserved {
            if !is_vendor_id(&reserved.prefix) {
                out.push(format!(
                    "reserved prefix {:?} must be a vendor ID: lower-case letters, digits and '-'",
                    reserved.prefix
                ));
            } else if !prefixes.insert(reserved.prefix.as_str()) {
                out.push(format!(
                    "reserved lists prefix {} more than once",
                    reserved.prefix
                ));
            }
            if !is_url_prefix(&reserved.url) {
                out.push(format!(
                    "reserved url {:?} of prefix {} must be an https:// URL that ends with '/'",
                    reserved.url, reserved.prefix
                ));
            }
        }
        out
    }

    /// Whether an entry URL may name `authority` (`host[:port]`).
    pub fn allows(&self, authority: &str) -> bool {
        self.hosts
            .as_ref()
            .is_none_or(|hosts| hosts.iter().any(|h| h == authority))
    }

    /// The `reserved` entry that the ID `id` falls under.
    pub fn reserved_for(&self, id: &str) -> Option<&Reserved> {
        self.reserved.iter().find(|r| {
            id == r.prefix
                || id
                    .strip_prefix(r.prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('-'))
        })
    }
}

impl Entry {
    /// Parses and checks `vendors/<id>.toml` on its own; the rules that
    /// need `index.toml` or the other entries are the check's.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let entry: Self = parse_schema(text)?;
        let problems = entry.problems();
        if problems.is_empty() {
            Ok(entry)
        } else {
            Err(problems)
        }
    }

    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !is_vendor_id(&self.id) {
            out.push(format!(
                "id {:?} must be a vendor ID: lower-case letters, digits and '-', starting with a letter or digit",
                self.id
            ));
        }
        if let Err(reason) = normalized_url(&self.url) {
            out.push(format!("url {:?} {reason}", self.url));
        }
        if self.owners.is_empty() {
            out.push("owners must name at least one person".to_string());
        }
        let mut owners = BTreeSet::new();
        for owner in &self.owners {
            if !is_line(owner) {
                out.push(format!(
                    "owners entry {owner:?} must be one line of at most {MAX_TEXT} characters without control characters or bidirectional controls"
                ));
            } else if !owners.insert(owner.as_str()) {
                out.push(format!("owners lists {owner} more than once"));
            }
        }
        if self.releases.is_empty() {
            out.push("releases must list at least one release".to_string());
        }
        let mut tags = BTreeSet::new();
        for release in &self.releases {
            if !is_tag(&release.tag) {
                out.push(format!(
                    "releases entry tag {:?} must be a tag name: letters, digits, '.', '_', '+', '-' and '/' between names that do not start with '.' or end with .lock, at most {MAX_TEXT} characters",
                    release.tag
                ));
            } else if !tags.insert(release.tag.as_str()) {
                out.push(format!("releases lists tag {} more than once", release.tag));
            }
            if let Some(reason) = &release.yanked
                && !is_line(reason)
            {
                out.push(format!(
                    "yanked of tag {} must be a reason: one line of at most {MAX_TEXT} characters without control characters or bidirectional controls",
                    release.tag
                ));
            }
        }
        out
    }

    /// The release of tag `tag`.
    pub fn release(&self, tag: &str) -> Option<&Release> {
        self.releases.iter().find(|r| r.tag == tag)
    }
}

impl Derived {
    /// Parses `derived/<id>.toml`. It must be laid out as
    /// [`Derived::render`] writes it: what bless wrote and nothing else.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let derived: Self = parse_schema(text)?;
        let mut problems = derived.problems();
        if problems.is_empty() {
            match derived.render() {
                Ok(written) if written == text => {}
                _ => problems.push(
                    "the file is not as `lunar index bless` writes it: it was edited by hand"
                        .to_string(),
                ),
            }
        }
        if problems.is_empty() {
            Ok(derived)
        } else {
            Err(problems)
        }
    }

    fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut tags = BTreeSet::new();
        for row in &self.releases {
            if !tags.insert(row.tag.as_str()) {
                out.push(format!("releases lists tag {} more than once", row.tag));
            }
            out.extend(row.problems(&self.id));
        }
        out
    }

    /// The file as `lunar index bless` writes it.
    pub fn render(&self) -> Result<String> {
        let body = toml::to_string(self).context("cannot serialize the derived file")?;
        // Rows keep the order of their fields: the tag and its commit
        // first, the plugins last.
        let options = lunar_style::Options {
            keep_order: true,
            ..lunar_style::Options::default()
        };
        lunar_style::fix_with_options(&format!("{DERIVED_HEADER}{body}"), &options)
            .context("cannot lay out the derived file")
    }

    /// The row of tag `tag`.
    pub fn release(&self, tag: &str) -> Option<&DerivedRelease> {
        self.releases.iter().find(|r| r.tag == tag)
    }
}

impl DerivedRelease {
    /// The problems of this row of entry `id`, each message starting
    /// `release <tag>:`. bless checks a new row with them before it writes
    /// it, so that it never writes a row that the index refuses.
    pub fn problems(&self, id: &str) -> Vec<String> {
        let mut out = Vec::new();
        if !is_commit(&self.commit) {
            out.push(format!(
                "release {}: commit {:?} must be 40 lower-case hexadecimal digits",
                self.tag, self.commit
            ));
        }
        let features = self.kind == Kind::Features;
        if features != self.namespace.is_some() {
            out.push(format!(
                "release {}: namespace is for kind features only, and kind features needs it",
                self.tag
            ));
        }
        // lunar prints these: only the characters a namespace and a
        // vendor ID may have. The empty namespace is lunar's alone.
        if let Some(namespace) = &self.namespace
            && !is_namespace(namespace, id == LUNAR_VENDOR)
        {
            out.push(format!(
                "release {}: namespace {namespace:?} must be lower-case letters, digits, '_' and '/', empty only for {LUNAR_VENDOR}",
                self.tag
            ));
        }
        text_problems(self, &mut out);
        for member in &self.members {
            if !is_vendor_id(&member.id) {
                out.push(format!(
                    "release {}: member ID {:?} must be a vendor ID: lower-case letters, digits and '-', starting with a letter or digit",
                    self.tag, member.id
                ));
            }
            if !is_namespace(&member.namespace, false) {
                out.push(format!(
                    "release {}: member namespace {:?} must be lower-case letters, digits, '_' and '/', not empty",
                    self.tag, member.namespace
                ));
            }
        }
        if !features && (!self.branches.is_empty() || !self.members.is_empty() || self.rust) {
            out.push(format!(
                "release {}: branches, members and rust are for kind features only",
                self.tag
            ));
        }
        if self.plugins.len() > super::MAX_PLUGINS {
            out.push(format!(
                "release {}: more than {} plugins",
                self.tag,
                super::MAX_PLUGINS
            ));
        }
        out
    }
}

/// The problems of the text of `row` that lunar prints, other than its
/// namespace and member IDs: each field in its own grammar, as lunar's
/// parsers take it from the release, and the rest as free text
/// ([`is_text`]). `hooks`, `permission` and `entry` are read as their
/// kinds.
fn text_problems(row: &DerivedRelease, out: &mut Vec<String>) {
    let tag = &row.tag;
    if !is_name(&row.name) {
        out.push(format!(
            "release {tag}: name {:?} must be {NAME_RULE}",
            row.name
        ));
    }
    let mut text = |field: &str, value: &str| {
        if !is_text(value) {
            out.push(format!(
                "release {tag}: {field} {value:?} must be {TEXT_RULE}"
            ));
        }
    };
    if let Some(description) = &row.description {
        text("description", description);
    }
    text("license", &row.license);
    if let Some(lunar) = &row.lunar
        && !is_version(lunar)
    {
        out.push(format!(
            "release {tag}: lunar {lunar:?} must look like \"0.2\" or \"0.2.1\""
        ));
    }
    for branch in &row.branches {
        if branch != ANY_BRANCH && !is_identifier(branch) {
            out.push(format!(
                "release {tag}: branch {branch:?} must be \"*\" or a branch name: letters, digits, '-', '_' and '.', not starting with '-' or '.'"
            ));
        }
    }
    requires_problems(tag, &row.requires, out);
    for member in &row.members {
        requires_problems(tag, &member.requires, out);
    }
    for plugin in &row.plugins {
        plugin_problems(tag, plugin, out);
    }
}

/// The problems of the vendor `requires` entries `deps` of release `tag`.
fn requires_problems(tag: &str, deps: &[VendorDep], out: &mut Vec<String>) {
    for dep in deps {
        let (id, namespace) = match dep {
            VendorDep::Hard(id) => (id, None),
            VendorDep::Optional(dep) => (&dep.id, Some(&dep.namespace)),
            VendorDep::Plugins(dep) => (&dep.id, None),
        };
        if !is_vendor_id(id) {
            out.push(format!(
                "release {tag}: requires ID {id:?} must be a vendor ID: lower-case letters, digits and '-', starting with a letter or digit"
            ));
        }
        // vendor.toml's grammar: "" names lunar's root namespace, for
        // root and member entries alike.
        if let Some(namespace) = namespace
            && !(namespace.is_empty() || is_member_dir(namespace))
        {
            out.push(format!(
                "release {tag}: requires namespace {namespace:?} must be \"\" or a directory path of 1 to {} names of lower-case letters, digits and '_'",
                MAX_FEATURE_ID_DEPTH - 1
            ));
        }
    }
}

/// The problems of the plugin row `plugin` of release `tag`.
fn plugin_problems(tag: &str, plugin: &DerivedPlugin, out: &mut Vec<String>) {
    let name = &plugin.name;
    if !discover::valid_name(name) {
        out.push(format!(
            "release {tag}: plugin name {name:?} must be lower-case letters, digits and '-', starting with a letter or digit, at most 63 characters"
        ));
    }
    let mut bad = |what: &str, value: &str, rule: &str| {
        out.push(format!(
            "release {tag}: plugin {name:?}: {what} {value:?} must be {rule}"
        ));
    };
    if let Some(vendor) = &plugin.vendor
        && !is_vendor_id(vendor)
    {
        bad("vendor", vendor, "a vendor ID");
    }
    if !is_text(&plugin.version) {
        bad("version", &plugin.version, TEXT_RULE);
    }
    if !is_text(&plugin.summary) {
        bad("summary", &plugin.summary, TEXT_RULE);
    }
    if let Some(table) = &plugin.table
        && !keys::valid_name(table)
    {
        bad("table", table, "a table name");
    }
    for key in &plugin.keys {
        let valid = key
            .split_once('.')
            .is_some_and(|(table, name)| keys::valid_name(table) && keys::valid_name(name));
        if !valid {
            bad("key", key, "<table>.<name>");
        }
    }
    for command in &plugin.commands {
        if !is_command(command) {
            bad("command", command, "a command name");
        }
    }
    for source in &plugin.reads {
        if !SOURCE_NAMES.contains(&source.as_str()) {
            bad("reads entry", source, "vendor, lunar or plugins");
        }
    }
    for data in &plugin.data {
        if !valid_data_name(data) {
            bad("data name", data, "a data directory's name");
        }
    }
    for entry in &plugin.requires {
        if let Some(other) = &entry.plugin
            && !discover::valid_name(other)
        {
            bad("requires plugin", other, "a plugin name");
        }
        if let Some(feature) = &entry.feature
            && !is_feature_id(feature)
        {
            bad("requires feature", feature, "a feature ID");
        }
        if let Some(enables) = &entry.enables
            && !is_text(enables)
        {
            bad("requires enables", enables, TEXT_RULE);
        }
    }
}

/// A command name as plugin.toml takes it: `^[a-z][a-z0-9-]{0,31}$`.
fn is_command(name: &str) -> bool {
    name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// What [`is_name`] takes, for messages.
const NAME_RULE: &str = "one line without control characters, bidirectional controls or '$'";

/// A vendor name as vendor.toml takes it (it titles the generated Kconfig
/// menu): not blank, one line without control characters or `$`, and
/// without the bidirectional controls that free text may not hold either.
fn is_name(text: &str) -> bool {
    !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || c == '$' || is_bidi_control(c))
}

/// What [`is_text`] takes, for messages.
const TEXT_RULE: &str =
    "free text: no control characters but tabs and line breaks, no bidirectional controls";

/// Free text as vendor.toml and plugin.toml take it: a multi-line TOML
/// string gives line breaks (`\n`, or `\r\n` from a file with CRLF line
/// ends) and may hold tabs. No other control character, and none of the
/// bidirectional controls that `display_text` escapes, so that the text
/// cannot move the cursor or hide or reorder what is printed around it.
fn is_text(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let taken = match c {
            '\t' | '\n' => true,
            '\r' => chars.peek() == Some(&'\n'),
            c if is_bidi_control(c) => false,
            c => !c.is_control(),
        };
        if !taken {
            return false;
        }
    }
    true
}

/// `X.Y` or `X.Y.Z` of decimal numbers, the `lunar_version` that
/// vendor.toml takes.
fn is_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts.iter().all(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u64>().is_ok()
        })
}

/// `url` in the form trust.toml compares (`host[:port]/path`), or why the
/// index does not take it: only `https://` URLs that trust.toml accepts.
pub fn normalized_url(url: &str) -> Result<String, String> {
    if !url.starts_with("https://") {
        return Err("must be an https:// URL".to_string());
    }
    trust::normalize(url)
}

/// The `host[:port]` of a normalized URL.
pub fn authority(normalized: &str) -> &str {
    normalized.split('/').next().unwrap_or(normalized)
}

/// One line of 1 to [`MAX_TEXT`] characters with a character that is not
/// whitespace, and no control characters or bidirectional controls.
fn is_line(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_TEXT
        && !text.chars().any(|c| c.is_control() || is_bidi_control(c))
}

/// Whether `text` has only lower-case letters, digits, `_` and `/`, the
/// characters of a namespace; empty only where `empty` allows it (the
/// root namespace of lunar's repository).
fn is_namespace(text: &str, empty: bool) -> bool {
    (empty || !text.is_empty())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'/')
}

/// `host` or `host:port`, lower case, as [`authority`] gives it.
fn is_authority(text: &str) -> bool {
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    let port_ok = port.is_none_or(|port| {
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
    });
    host_ok && port_ok
}

/// An `https://` URL that ends with '/', with nothing that a URL prefix
/// should not hold (a user, a query, a fragment, whitespace).
fn is_url_prefix(text: &str) -> bool {
    text.strip_prefix("https://").is_some_and(|rest| {
        rest.contains('/')
            && text.ends_with('/')
            && text.bytes().all(|b| b.is_ascii_graphic())
            && !text.contains(['@', '?', '#', '\\'])
    })
}

/// A tag name that git takes and that needs no quoting: names of letters,
/// digits, '.', '_', '+' and '-' joined by '/', none of them starting with
/// '.' or ending with `.lock`, the last not ending with '.'.
pub fn is_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= MAX_TEXT
        && !tag.ends_with('.')
        && tag.split('/').all(|name| {
            !name.is_empty()
                && !name.starts_with('.')
                && !name.ends_with(".lock")
                && !name.contains("..")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
        })
}

/// 40 lower-case hexadecimal digits.
pub fn is_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_plain_git_tag_names() {
        for tag in ["v0.1.0", "release/2026-12", "v1+build.2", "1"] {
            assert!(is_tag(tag), "{tag}");
        }
        for tag in [
            "", "v1.", ".v1", "a/.b", "a..b", "a//b", "/a", "a/", "v1.lock", "v{1}", "v 1", "v@1",
            "a~1", "a^1", "a:1",
        ] {
            assert!(!is_tag(tag), "{tag}");
        }
    }

    #[test]
    fn reserved_ids_are_the_prefix_and_its_dashed_names() {
        let file = IndexFile::parse(
            "schema = 1\nreserved = [\n  {\n    prefix = \"lunar\",\n    url = \"https://github.com/lunar-example/\",\n  },\n]\n",
        )
        .unwrap();
        assert!(file.reserved_for("lunar").is_some());
        assert!(file.reserved_for("lunar-plugins").is_some());
        assert!(file.reserved_for("lunarx").is_none());
        assert!(file.reserved_for("acme").is_none());
        assert!(file.allows("example.com"));
    }

    #[test]
    fn index_files_say_what_is_wrong() {
        let problems = IndexFile::parse(
            "schema = 1\nhosts = [\n  \"GitHub.com\",\n  \"a.com\",\n  \"a.com\",\n]\nreserved = [\n  {\n    prefix = \"Lunar\",\n    url = \"https://github.com/x\",\n  },\n]\n",
        )
        .unwrap_err();
        assert_eq!(problems.len(), 4, "{problems:?}");
        let newer = IndexFile::parse("schema = 2\n").unwrap_err();
        assert!(newer[0].contains("unsupported schema 2"), "{newer:?}");
        let unknown = IndexFile::parse("schema = 1\nname = \"x\"\n").unwrap_err();
        assert!(unknown[0].contains("unknown field"), "{unknown:?}");
    }

    /// A row of kind features with every field that lunar prints set.
    fn printed() -> Derived {
        #[derive(Deserialize)]
        struct Requires {
            requires: Vec<VendorDep>,
        }
        let Requires { requires } = toml::from_str(
            "requires = [\"lunar\", { id = \"acme-opt\", namespace = \"opt\", optional = true }, { id = \"acme-tools\", features = false }]",
        )
        .unwrap();
        let entry = |plugin: Option<&str>, feature: Option<&str>| requires::Entry {
            plugin: plugin.map(str::to_string),
            feature: feature.map(str::to_string),
            optional: feature.is_some(),
            enables: feature.map(|_| "x".to_string()),
        };
        Derived {
            schema: SCHEMA,
            id: "acme-kit".to_string(),
            releases: vec![DerivedRelease {
                tag: "v1".to_string(),
                commit: "a".repeat(40),
                kind: Kind::Features,
                name: "Acme kit".to_string(),
                description: Some("Kit".to_string()),
                license: "GPL-2.0-only".to_string(),
                lunar: Some("0.1".to_string()),
                namespace: Some("acme".to_string()),
                branches: vec!["*".to_string()],
                requires: requires.clone(),
                members: vec![DerivedMember {
                    id: "acme-sub".to_string(),
                    namespace: "acme/sub".to_string(),
                    requires,
                }],
                rust: false,
                plugins: vec![DerivedPlugin {
                    name: "gen".to_string(),
                    vendor: Some("acme-sub".to_string()),
                    version: "1".to_string(),
                    summary: "Generates".to_string(),
                    permission: Permission::Sandbox,
                    entry: Some(EntryKind::Bin),
                    hooks: vec![Stage::Plan],
                    table: Some("gen".to_string()),
                    keys: vec!["gen.mode".to_string()],
                    commands: vec!["gen".to_string()],
                    reads: vec!["vendor".to_string()],
                    data: vec!["gendata".to_string()],
                    requires: vec![entry(Some("other"), None), entry(None, Some("acme/drv/x"))],
                }],
            }],
        }
    }

    #[test]
    fn derived_text_that_lunar_prints_has_its_grammar() {
        assert_eq!(printed().problems(), Vec::<String>::new());
        type Change = fn(&mut DerivedRelease);
        let cases: [(Change, &str); 22] = [
            (
                |r| r.requires[0] = VendorDep::Hard("Lunar\u{1b}".to_string()),
                "release v1: requires ID \"Lunar\\u{1b}\" must be a vendor ID",
            ),
            (
                |r| {
                    if let VendorDep::Optional(dep) = &mut r.members[0].requires[1] {
                        dep.namespace = "opt\n".to_string();
                    }
                },
                "release v1: requires namespace \"opt\\n\" must be",
            ),
            (
                |r| r.plugins[0].name = "Gen".to_string(),
                "release v1: plugin name \"Gen\" must be",
            ),
            (
                |r| r.plugins[0].vendor = Some("acme sub".to_string()),
                "release v1: plugin \"gen\": vendor \"acme sub\" must be a vendor ID",
            ),
            (
                |r| r.plugins[0].table = Some("gen-x".to_string()),
                "release v1: plugin \"gen\": table \"gen-x\" must be a table name",
            ),
            (
                |r| r.plugins[0].keys[0] = "gen".to_string(),
                "release v1: plugin \"gen\": key \"gen\" must be <table>.<name>",
            ),
            (
                |r| r.plugins[0].commands[0] = "gen\u{7}".to_string(),
                "release v1: plugin \"gen\": command \"gen\\u{7}\" must be a command name",
            ),
            (
                |r| r.plugins[0].reads[0] = "home".to_string(),
                "release v1: plugin \"gen\": reads entry \"home\" must be vendor, lunar or plugins",
            ),
            (
                |r| r.plugins[0].data[0] = "../x".to_string(),
                "release v1: plugin \"gen\": data name \"../x\" must be",
            ),
            (
                |r| r.plugins[0].requires[0].plugin = Some("Other".to_string()),
                "release v1: plugin \"gen\": requires plugin \"Other\" must be a plugin name",
            ),
            (
                |r| r.plugins[0].requires[1].feature = Some("acme/Drv".to_string()),
                "release v1: plugin \"gen\": requires feature \"acme/Drv\" must be a feature ID",
            ),
            (
                |r| r.plugins[0].requires[1].enables = Some("x\r".to_string()),
                "release v1: plugin \"gen\": requires enables \"x\\r\" must be free text",
            ),
            (
                |r| r.plugins[0].summary = "Gen\u{1b}[8m".to_string(),
                "release v1: plugin \"gen\": summary \"Gen\\u{1b}[8m\" must be free text",
            ),
            (
                |r| r.description = Some("Kit\u{1b}[8m".to_string()),
                "release v1: description \"Kit\\u{1b}[8m\" must be free text",
            ),
            (
                |r| r.name = "Acme\tkit".to_string(),
                "release v1: name \"Acme\\tkit\" must be one line",
            ),
            (
                |r| r.name = "Acme\n".to_string(),
                "release v1: name \"Acme\\n\" must be one line",
            ),
            (
                |r| r.name = "Acme $kit".to_string(),
                "release v1: name \"Acme $kit\" must be one line",
            ),
            (
                |r| r.name = "Acme\u{200f}".to_string(),
                "release v1: name \"Acme\\u{200f}\" must be one line",
            ),
            (
                |r| r.license = "GPL-2.0\u{202e}".to_string(),
                "release v1: license \"GPL-2.0\\u{202e}\" must be free text",
            ),
            (
                |r| r.lunar = Some("0.1\n".to_string()),
                "release v1: lunar \"0.1\\n\" must look like",
            ),
            (
                |r| r.branches[0] = "main\u{1b}".to_string(),
                "release v1: branch \"main\\u{1b}\" must be",
            ),
            (
                |r| r.plugins[0].version = "1\u{9b}2J".to_string(),
                "release v1: plugin \"gen\": version \"1\\u{9b}2J\" must be free text",
            ),
        ];
        for (change, text) in cases {
            let mut derived = printed();
            change(&mut derived.releases[0]);
            let problems = derived.problems();
            assert!(
                problems.len() == 1 && problems[0].starts_with(text),
                "{text:?} in {problems:#?}"
            );
        }
    }

    #[test]
    fn free_text_keeps_tabs_and_line_breaks() {
        let mut derived = printed();
        let row = &mut derived.releases[0];
        row.description = Some("One sentence.\nAnother one.\r\n".to_string());
        row.license = "GPL-2.0-only\n".to_string();
        row.plugins[0].version = "1\t(beta)".to_string();
        row.plugins[0].summary = "Generates\nsources".to_string();
        assert_eq!(derived.problems(), Vec::<String>::new());
        let text = derived.render().unwrap();
        assert_eq!(Derived::parse(&text).unwrap(), derived);
        let refused = [
            "a\rb",
            "a\u{2066}b",
            "a\u{85}b",
            "a\u{61c}b",
            "a\u{200e}b",
            "a\u{200f}b",
        ];
        for lone in refused {
            assert!(!is_text(lone), "{lone:?}");
        }
    }

    #[test]
    fn owners_and_yank_reasons_hold_no_bidirectional_control() {
        let entry = |owner: &str, reason: &str| Entry {
            schema: SCHEMA,
            id: "x".to_string(),
            url: "https://github.com/x/y".to_string(),
            owners: vec![owner.to_string()],
            releases: vec![Release {
                tag: "v1".to_string(),
                yanked: Some(reason.to_string()),
            }],
        };
        assert_eq!(entry("Ann", "broken").problems(), Vec::<String>::new());
        for mark in ['\u{61c}', '\u{200f}', '\u{202e}', '\u{2066}'] {
            let problems = entry(&format!("Ann{mark}"), &format!("broken{mark}")).problems();
            assert!(
                problems.len() == 2
                    && problems[0].starts_with("owners entry")
                    && problems[1].starts_with("yanked of tag v1"),
                "{mark:?} in {problems:#?}"
            );
        }
    }

    #[test]
    fn an_optional_requires_entry_may_name_the_root_namespace() {
        let mut derived = printed();
        let row = &mut derived.releases[0];
        for deps in [&mut row.requires, &mut row.members[0].requires] {
            let VendorDep::Optional(dep) = &mut deps[1] else {
                panic!("the fixture's second requires entry is optional: {deps:?}");
            };
            dep.id = LUNAR_VENDOR.to_string();
            dep.namespace = String::new();
        }
        assert_eq!(derived.problems(), Vec::<String>::new());
    }

    #[test]
    fn only_lunar_has_the_empty_root_namespace() {
        let mut derived = printed();
        derived.releases[0].namespace = Some(String::new());
        let problems = derived.problems();
        assert!(
            problems.len() == 1
                && problems[0].starts_with("release v1: namespace \"\" must be lower-case letters, digits, '_' and '/', empty only for lunar"),
            "{problems:#?}"
        );
        derived.id = LUNAR_VENDOR.to_string();
        assert_eq!(derived.problems(), Vec::<String>::new());
    }

    #[test]
    fn a_derived_file_round_trips_as_bless_writes_it() {
        let derived = Derived {
            schema: SCHEMA,
            id: "lunar-plugins".to_string(),
            releases: vec![DerivedRelease {
                tag: "v0.1.0".to_string(),
                commit: "a".repeat(40),
                kind: Kind::Plugins,
                name: "Plugins".to_string(),
                description: None,
                license: "Apache-2.0".to_string(),
                lunar: Some("0.1".to_string()),
                namespace: None,
                branches: Vec::new(),
                requires: Vec::new(),
                members: Vec::new(),
                rust: false,
                plugins: vec![DerivedPlugin {
                    name: "publish".to_string(),
                    vendor: None,
                    version: "1".to_string(),
                    summary: "Publishes".to_string(),
                    permission: Permission::Host,
                    entry: Some(EntryKind::Cargo),
                    hooks: vec![Stage::Plan],
                    table: None,
                    keys: Vec::new(),
                    commands: vec!["publish".to_string()],
                    reads: Vec::new(),
                    data: Vec::new(),
                    requires: Vec::new(),
                }],
            }],
        };
        let text = derived.render().unwrap();
        assert!(text.starts_with(DERIVED_HEADER), "{text}");
        assert!(!text.contains("[["), "{text}");
        assert_eq!(Derived::parse(&text).unwrap(), derived);
        let edited = text.replace("Publishes", "Publishes everything");
        let problems = Derived::parse(&edited.replace("\n  ", "\n ")).unwrap_err();
        assert!(problems[0].contains("edited by hand"), "{problems:?}");
    }
}
