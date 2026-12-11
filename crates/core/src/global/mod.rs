// SPDX-License-Identifier: Apache-2.0
//! Global vendors: vendors without features that `lunar vendor add
//! --global` installs from the official index for lunar's user, whose
//! command plugins run in any project and outside one. They are kept in
//! `$XDG_DATA_HOME/lunar/` (`~/.local/share/lunar/` without
//! `XDG_DATA_HOME`), beside the record of `lunar tool install`
//! ([`crate::tool::registry`]):
//!
//! ```text
//! global.toml        the vendors and the approved command plugins
//! global.toml.lock   held alone by a writer, shared by the readers
//! vendors/<key>.git  a bare repository per vendor: the imported objects
//!                    and refs/tags/<tag>; plugins are read from commits
//! ```
//!
//! ```toml
//! schema = 1
//! vendor = [
//!   {
//!     id = "acme-tools",
//!     url = "https://github.com/acme/lunar-tools",
//!     tag = "v1.2.0",
//!     commit = "<40 hex digits>",
//!   },
//! ]
//! plugin = [
//!   {
//!     name = "kfmt",
//!     from = "global:acme-tools",
//!     path = "plugins/kfmt",
//!     commit = "<40 hex digits>",
//!     permission = "sandbox",
//!     commands = [
//!       "kfmt",
//!     ],
//!     reads = [
//!       "vendor",
//!     ],
//!   },
//! ]
//! ```
//!
//! A `plugin` row is the record of what lunar's user approved on the
//! terminal: a plugin runs only while the row that its commit gives
//! ([`approval_row`]) equals the recorded one, field by field. Only plugins
//! that do nothing but provide commands get a row ([`usable`]): hooks,
//! profile keys, tables and data act on a project's build, which a global
//! vendor never takes part in.
//!
//! The directory and its files must belong to lunar's user and be
//! writable by nobody else, may not be inside the project lunar runs in,
//! and are opened without following links. Only `--global` commands write
//! them; what a project holds never does.

pub mod discover;
pub mod install;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::infra::error::ConfigError;
use crate::infra::user_dir::{self, Rules};
use crate::plugin::{Manifest, Permission, command, tree};

/// The file of the global vendors.
pub const FILE: &str = "global.toml";
const LOCK_FILE: &str = "global.toml.lock";
/// The directory of the bare repositories, below the data directory.
pub const VENDORS_DIR: &str = "vendors";
const SCHEMA: u32 = 1;
/// The most of global.toml that lunar reads.
const LIMIT: u64 = 4 << 20;
/// The prefix of the `from` of a global plugin: `global:<id>`.
pub const FROM_PREFIX: &str = "global:";

/// How the data directory of the global vendors is refused.
pub const DATA_RULES: Rules = Rules {
    what: "the directory of the global vendors",
    code: "config.invalid",
    variable: "XDG_DATA_HOME",
};

/// How the cache of the global plugins is refused.
pub const CACHE_RULES: Rules = Rules {
    what: "the cache of the global plugins",
    code: "config.invalid",
    variable: "XDG_CACHE_HOME",
};

/// How LUNAR_HOME outside a project is refused.
pub const HOME_RULES: Rules = Rules {
    what: "LUNAR_HOME outside a project",
    code: "config.invalid",
    variable: "LUNAR_HOME or XDG_CACHE_HOME",
};

/// One global vendor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalVendor {
    /// The vendor ID of the official index.
    pub id: String,
    /// The repository URL as the index writes it (`https://...`); its
    /// normalized form ([`crate::index::format::normalized_url`]) is its
    /// identity.
    pub url: String,
    /// The release.
    pub tag: String,
    /// The commit of the tag, which the index pins.
    pub commit: String,
}

impl GlobalVendor {
    /// The normalized URL; the empty string for a URL that does not
    /// normalize (which [`Document::check`] refuses).
    pub fn identity(&self) -> String {
        crate::index::format::normalized_url(&self.url).unwrap_or_default()
    }

    /// `global:<id>`.
    pub fn from(&self) -> String {
        format!("{FROM_PREFIX}{}", self.id)
    }
}

/// One approved command plugin of a global vendor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalPlugin {
    pub name: String,
    /// `global:<id>`: the vendor of global.toml that declares it.
    pub from: String,
    /// The plugin directory in the vendor repository.
    pub path: String,
    /// The commit of its vendor's row.
    pub commit: String,
    /// Always `sandbox`: a command plugin runs nowhere else.
    pub permission: Permission,
    /// The commands it provides, as plugin.toml lists them.
    pub commands: Vec<String>,
    /// The sources the commands read, as plugin.toml lists them.
    #[serde(default)]
    pub reads: Vec<String>,
}

impl GlobalPlugin {
    /// The row without its commit: what a terminal confirmed, which an
    /// update to another commit keeps when nothing else changes.
    pub fn approved(&self) -> GlobalPlugin {
        GlobalPlugin {
            commit: String::new(),
            ..self.clone()
        }
    }

    /// The vendor ID of `from`.
    pub fn vendor(&self) -> &str {
        self.from.strip_prefix(FROM_PREFIX).unwrap_or(&self.from)
    }
}

/// global.toml.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub schema: u32,
    #[serde(default)]
    pub vendor: Vec<GlobalVendor>,
    #[serde(default)]
    pub plugin: Vec<GlobalPlugin>,
}

/// Why `manifest` gets no row of global.toml, or `None` when it is a
/// plugin that only provides commands: commands, no build hooks, no
/// gates or inspect table, no profile keys or table, no data directories.
/// A command plugin has an entry and permission sandbox already
/// (plugin.toml's own rules). Its entry may not be `bin`: that program is
/// looked for next to lunar or on PATH, so the approved commit does not
/// pin it. [`Document::check`] cannot see the entry; this is where it is
/// refused.
pub fn usable(manifest: &Manifest) -> Option<String> {
    let mut acts = Vec::new();
    if !manifest.hooks.is_empty() {
        acts.push("build hooks");
    }
    if manifest.gates.is_some() {
        acts.push("gates");
    }
    if manifest.inspect.is_some() {
        acts.push("an inspect table");
    }
    if !manifest.keys.is_empty() || manifest.table.is_some() {
        acts.push("profile keys");
    }
    if !manifest.data.is_empty() {
        acts.push("data directories");
    }
    if manifest.commands.is_empty() {
        return Some(
            "it provides no command; only command plugins run as global plugins".to_string(),
        );
    }
    if !acts.is_empty() {
        return Some(format!(
            "it has {}, which act only on a project's build, and no global vendor takes part in one",
            acts.join(", ")
        ));
    }
    if manifest.permission != Permission::Sandbox || manifest.entry.is_empty() {
        return Some("a command plugin needs an entry and permission sandbox".to_string());
    }
    if manifest.entry.bin.is_some() {
        return Some(
            "its entry is bin, a program that lunar finds next to itself or on PATH, not in the approved commit; a global plugin needs an exec or cargo entry".to_string(),
        );
    }
    None
}

/// The row of global.toml for the plugin `manifest` that the vendor `id`
/// declares at `path` of `commit`.
pub fn approval_row(manifest: &Manifest, id: &str, path: &str, commit: &str) -> GlobalPlugin {
    GlobalPlugin {
        name: manifest.name.clone(),
        from: format!("{FROM_PREFIX}{id}"),
        path: path.to_string(),
        commit: commit.to_string(),
        permission: manifest.permission,
        commands: manifest.commands.clone(),
        reads: manifest.reads.clone(),
    }
}

fn is_command(name: &str) -> bool {
    name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !command::BUILTIN_COMMANDS.contains(&name)
}

impl Document {
    /// An empty document.
    pub fn new() -> Self {
        Self {
            schema: SCHEMA,
            vendor: Vec::new(),
            plugin: Vec::new(),
        }
    }

    /// Reads `text` as global.toml: the schema this lunar writes, every
    /// row well formed ([`Document::check`]).
    pub fn parse(text: &str) -> Result<Self, String> {
        let document: Document =
            toml::from_str(text).map_err(|err| err.to_string().trim_end().to_string())?;
        if document.schema != SCHEMA {
            return Err(format!(
                "unsupported schema {} (this lunar reads schema {SCHEMA})",
                document.schema
            ));
        }
        document.check()?;
        Ok(document)
    }

    /// Why the rows are not ones that lunar writes: a vendor's ID, URL,
    /// tag or commit malformed, two vendors with one ID or one normalized
    /// URL; a plugin of no listed vendor or of another commit than its
    /// vendor's, a malformed name, path, command or source, a permission
    /// other than sandbox, no command; two plugins with one name, or one
    /// command provided twice.
    pub fn check(&self) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        let mut urls = BTreeSet::new();
        for vendor in &self.vendor {
            let bad = |what: &str| Err(format!("vendor {:?}: {what}", vendor.id));
            if !crate::build::vendor_manifest::is_vendor_id(&vendor.id) {
                return bad("the ID is not a vendor ID");
            }
            let Ok(identity) = crate::index::format::normalized_url(&vendor.url) else {
                return bad("the URL is not an https:// URL that lunar accepts");
            };
            if !crate::index::format::is_tag(&vendor.tag) {
                return bad("the tag is not a tag name");
            }
            if !crate::index::format::is_commit(&vendor.commit) {
                return bad("the commit is not 40 lower-case hexadecimal digits");
            }
            if !ids.insert(vendor.id.as_str()) {
                return bad("listed twice");
            }
            if !urls.insert(identity) {
                return bad("its URL is another vendor's too");
            }
        }
        let mut names = BTreeSet::new();
        let mut commands = BTreeSet::new();
        for plugin in &self.plugin {
            let bad = |what: &str| Err(format!("plugin {:?}: {what}", plugin.name));
            if !crate::plugin::discover::valid_name(&plugin.name) {
                return bad("the name is not a plugin name");
            }
            let Some(vendor) = self.vendor.iter().find(|v| v.from() == plugin.from) else {
                return bad("its from names no vendor of the file");
            };
            if plugin.commit != vendor.commit {
                return bad("its commit is not its vendor's");
            }
            if !crate::plugin::vendor::valid_path(&plugin.path)
                || plugin.path.rsplit('/').next() != Some(plugin.name.as_str())
            {
                return bad("the path is not a plugin directory of that name");
            }
            if plugin.permission != Permission::Sandbox {
                return bad("the permission is not sandbox");
            }
            if plugin.commands.is_empty() {
                return bad("it provides no command");
            }
            let mut own = BTreeSet::new();
            for name in &plugin.commands {
                if !is_command(name) || !own.insert(name.as_str()) {
                    return bad("a command name is malformed, built in or listed twice");
                }
                if !commands.insert(name.as_str()) {
                    return bad("a command is another plugin's too");
                }
            }
            let mut sources = BTreeSet::new();
            for name in &plugin.reads {
                if !command::SOURCE_NAMES.contains(&name.as_str()) || !sources.insert(name) {
                    return bad("a source of reads is unknown or listed twice");
                }
            }
            if !names.insert(plugin.name.as_str()) {
                return bad("listed twice");
            }
        }
        Ok(())
    }

    /// The vendor `id`.
    pub fn vendor(&self, id: &str) -> Option<&GlobalVendor> {
        self.vendor.iter().find(|v| v.id == id)
    }

    /// The plugin rows of the vendor `id`, in file order.
    pub fn plugins_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a GlobalPlugin> + 'a {
        self.plugin.iter().filter(move |p| p.vendor() == id)
    }

    /// The text that [`Store::save`] writes: the rows checked
    /// ([`Document::check`]), the text no larger than lunar reads, so that
    /// a write never leaves a global.toml that no command can read.
    pub fn writable(&self) -> Result<String> {
        self.writable_within(LIMIT)
    }

    /// [`Document::writable`] with `limit` for the most that lunar reads.
    pub(crate) fn writable_within(&self, limit: u64) -> Result<String> {
        self.check()
            .map_err(|why| anyhow!("refusing to write global.toml: {why}"))?;
        let text = self.render()?;
        if text.len() as u64 > limit {
            return Err(ConfigError::new(format!(
                "{FILE} would be {} bytes, more than the {limit} bytes that lunar reads; nothing was written",
                text.len()
            ))
            .with_code("config.invalid")
            .with_hint("global.toml holds the rows of every global vendor; remove a global vendor that is no longer used, then run the command again")
            .with_next("lunar vendor show --global")
            .into());
        }
        Ok(text)
    }

    /// The text lunar writes: vendors by ID, plugins by name, laid out as
    /// lunar lays out TOML.
    pub fn render(&self) -> Result<String> {
        let mut document = self.clone();
        document.schema = SCHEMA;
        document.vendor.sort_by(|a, b| a.id.cmp(&b.id));
        document.plugin.sort_by(|a, b| a.name.cmp(&b.name));
        let body = toml::to_string(&document).context("cannot serialize global.toml")?;
        let text = format!("# Written by `lunar vendor add --global`; do not edit.\n{body}");
        lunar_style::fix(&text).context("cannot lay out global.toml")
    }
}

/// The data directory: [`crate::tool::registry::dir`].
pub fn dir() -> Result<PathBuf> {
    crate::tool::registry::dir()
}

/// The name of the bare repository of `url` below [`VENDORS_DIR`]: the
/// first 32 hexadecimal digits of the SHA-256 of its normalized form, with
/// `.git`.
pub fn repository_name(url: &str) -> Result<String, String> {
    let normalized = crate::index::format::normalized_url(url)?;
    let digest = Sha256::digest(normalized.as_bytes());
    let key: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{key}.git"))
}

/// Whether `repo`, a bare repository of [`VENDORS_DIR`], exists: `false`
/// when nothing is there; an error when something is there that is not a
/// bare repository of its own, lunar's user's alone. Git never looks for
/// a repository above `repo` ([`crate::infra::git::clone_command`]), so a
/// broken one is never read as the repository that holds the data
/// directory (a home directory kept in git, say). Run before anything is
/// read from `repo` or imported into it.
pub fn bare_repository(tmp: &Path, repo: &Path) -> Result<bool> {
    if std::fs::symlink_metadata(repo).is_err() {
        return Ok(false);
    }
    if DATA_RULES.own_dir(repo)?.is_none() {
        return Ok(false);
    }
    let answer = crate::infra::git::clone_output(
        tmp,
        repo,
        &["rev-parse", "--is-bare-repository", "--absolute-git-dir"],
    )
    .map(|out| String::from_utf8_lossy(&out).into_owned());
    let real = std::fs::canonicalize(repo)
        .with_context(|| format!("cannot resolve {}", repo.display()))?;
    let text = match answer {
        Ok(text) => text,
        Err(err) => {
            // Git may refuse a sound repository (safe.bareRepository =
            // explicit, say): never ask to remove it.
            let quoted = crate::config::trust::shell_quote(&repo.display().to_string());
            return Err(ConfigError::new(format!(
                "git cannot read {} as a bare repository: {err:#}; a git setting such as safe.bareRepository may refuse it",
                repo.display()
            ))
            .with_code(DATA_RULES.code)
            .with_exit_code(1)
            .with_hint("check what git reports there; if a git setting refuses the bare repository, allow it for this directory, and if it is not a repository at all, move it away and run `lunar vendor update --global <id>`, which makes it again")
            .with_next(format!("git -C {quoted} rev-parse --is-bare-repository"))
            .with_next("git config --show-origin --get-all safe.bareRepository")
            .into());
        }
    };
    if text.lines().collect::<Vec<_>>() == ["true", &real.to_string_lossy()] {
        return Ok(true);
    }
    Err(DATA_RULES
        .unusable(
            format!(
                "{} is not a bare repository of its own; remove it, and lunar makes it again on the next `lunar vendor add --global` or `update --global`",
                repo.display()
            ),
            repo,
        )
        .into())
}

/// The cache of the global plugins: `$XDG_CACHE_HOME/lunar/plugin-cache/
/// global` (`$HOME/.cache/lunar/...`), checked ([`Rules::check`]) and made
/// when missing.
pub fn plugin_cache(project: Option<&Path>) -> Result<PathBuf> {
    plugin_cache_in(user_dir::cache_base(), project)
}

/// [`plugin_cache`] below `base` (`$XDG_CACHE_HOME/lunar`), which
/// [`user_dir::cache_base`] gives.
pub(crate) fn plugin_cache_in(base: Option<PathBuf>, project: Option<&Path>) -> Result<PathBuf> {
    let base = base.ok_or_else(|| {
        anyhow!(
            CACHE_RULES.unusable(
                "neither XDG_CACHE_HOME nor HOME is an absolute path, so lunar has no place for the cache of the global plugins",
                Path::new("."),
            )
        )
    })?;
    let dir = base.join("plugin-cache").join("global");
    CACHE_RULES.check(&dir, project)?;
    let parent = base.parent().unwrap_or(&base);
    CACHE_RULES.make_below(parent, &dir)?;
    Ok(dir)
}

/// LUNAR_HOME of a command that does not use a project's: the `--global`
/// commands, and the commands that run outside a project. `explicit`
/// (`--home`), else `$LUNAR_HOME`, else `$XDG_CACHE_HOME/lunar/home`
/// (`$HOME/.cache/lunar/home`); whichever it is, checked as the cache of
/// the global plugins is ([`Rules::check`]: outside `project`, the
/// project lunar runs in, when it runs in one) and made (0700) when
/// missing.
pub fn home(explicit: Option<&Path>, project: Option<&Path>) -> Result<crate::infra::home::Home> {
    use std::os::unix::fs::DirBuilderExt as _;
    let chosen = explicit.map(Path::to_path_buf).or_else(|| {
        std::env::var_os(crate::infra::home::HOME_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    let dir = match chosen {
        Some(dir) => {
            let dir = std::path::absolute(&dir).unwrap_or(dir);
            HOME_RULES.check(&dir, project)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("cannot create LUNAR_HOME {}", dir.display()))?;
            if HOME_RULES.own_dir(&dir)?.is_none() {
                return Err(anyhow!("LUNAR_HOME {} vanished", dir.display()));
            }
            dir
        }
        None => {
            let base = user_dir::cache_base().ok_or_else(|| {
                anyhow!(HOME_RULES.unusable(
                    "neither LUNAR_HOME, XDG_CACHE_HOME nor HOME is an absolute path, so lunar has no LUNAR_HOME outside a project",
                    Path::new("."),
                ))
            })?;
            let dir = base.join("home");
            HOME_RULES.check(&dir, project)?;
            HOME_RULES.make_below(base.parent().unwrap_or(&base), &dir)?;
            dir
        }
    };
    Ok(crate::infra::home::Home::new(dir))
}

/// The data directory with its lock held: alone for a writer, shared for
/// a reader.
pub struct Store {
    dir: PathBuf,
    handle: File,
    /// Held until dropped.
    _lock: File,
}

impl Store {
    /// The data directory for a `--global` command that writes: made
    /// (0700) when missing, checked, its lock held alone.
    pub fn exclusive(project: Option<&Path>) -> Result<Self> {
        Self::exclusive_in(dir()?, project)
    }

    /// [`Store::exclusive`] of the data directory `dir`.
    pub(crate) fn exclusive_in(dir: PathBuf, project: Option<&Path>) -> Result<Self> {
        DATA_RULES.safe_ancestors(&dir)?;
        if let Some(project) = project {
            DATA_RULES.outside(&dir, project)?;
        }
        let base = dir.parent().unwrap_or(&dir).to_path_buf();
        let handle = DATA_RULES.make_below(&base, &dir)?;
        let store = Self::with_lock(dir, handle, true)?.context("the data directory vanished")?;
        store._lock.lock().context("cannot lock global.toml")?;
        Ok(store)
    }

    /// The data directory to read, its lock held shared; `None` when no
    /// `--global` command ever made it.
    pub fn shared(project: Option<&Path>) -> Result<Option<Self>> {
        Self::shared_in(dir()?, project)
    }

    /// [`Store::shared`] of the data directory `dir`.
    pub(crate) fn shared_in(dir: PathBuf, project: Option<&Path>) -> Result<Option<Self>> {
        DATA_RULES.safe_ancestors(&dir)?;
        if let Some(project) = project {
            DATA_RULES.outside(&dir, project)?;
        }
        let Some(handle) = DATA_RULES.own_dir(&dir)? else {
            return Ok(None);
        };
        let Some(store) = Self::with_lock(dir, handle, false)? else {
            return Ok(None);
        };
        store
            ._lock
            .lock_shared()
            .context("cannot lock global.toml")?;
        Ok(Some(store))
    }

    /// The store of the open data directory `handle`, with its lock file
    /// made when `create`; `None` without one otherwise.
    fn with_lock(dir: PathBuf, handle: File, create: bool) -> Result<Option<Self>> {
        let path = dir.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(create)
            .create(create)
            .truncate(false)
            .mode(0o600)
            .custom_flags(tree::no_follow())
            .open(tree::child_path(&handle, LOCK_FILE));
        let lock = match lock {
            Ok(lock) => lock,
            Err(err) if !create && err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(DATA_RULES
                    .unusable(
                        format!(
                            "cannot open {} (lunar does not follow a link there): {err}",
                            path.display()
                        ),
                        &path,
                    )
                    .into());
            }
        };
        if !lock.metadata()?.is_file() {
            return Err(DATA_RULES
                .unusable(format!("{} is not a regular file", path.display()), &path)
                .into());
        }
        DATA_RULES.own(&lock, &path)?;
        Ok(Some(Self {
            dir,
            handle,
            _lock: lock,
        }))
    }

    /// The data directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// global.toml's path.
    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    /// The bare repository of `url` (which may not exist yet), for the
    /// commands that write. Its directory `vendors` is opened from the
    /// checked data directory, made when missing: a link there is refused.
    pub fn repository(&self, url: &str) -> Result<PathBuf> {
        let name = repository_name(url).map_err(|why| anyhow!("{url}: {why}"))?;
        let vendors = self.dir.join(VENDORS_DIR);
        DATA_RULES.own_child(&self.handle, VENDORS_DIR, &vendors)?;
        Ok(vendors.join(name))
    }

    /// The bare repository of `url` for reading: `vendors` is checked as
    /// for [`Store::repository`] but never made. Without `vendors` there
    /// is no repository: nothing is at the path.
    pub fn repository_path(&self, url: &str) -> Result<PathBuf> {
        let name = repository_name(url).map_err(|why| anyhow!("{url}: {why}"))?;
        let vendors = self.dir.join(VENDORS_DIR);
        DATA_RULES.existing_child(&self.handle, VENDORS_DIR, &vendors)?;
        Ok(vendors.join(name))
    }

    /// global.toml; an empty document when the file is missing.
    /// `config.invalid` for a file that is not lunar's or does not read.
    pub fn read(&self) -> Result<Document> {
        let path = self.path();
        let file = match tree::open_child(&self.handle, OsStr::new(FILE), false) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::new()),
            Err(err) => {
                return Err(DATA_RULES
                    .unusable(
                        format!(
                            "cannot open {} (lunar does not follow a link there): {err}",
                            path.display()
                        ),
                        &path,
                    )
                    .into());
            }
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(DATA_RULES
                .unusable(format!("{} is not a regular file", path.display()), &path)
                .into());
        }
        DATA_RULES.own(&file, &path)?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid(&path, format!("larger than {LIMIT} bytes")).into());
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Err(invalid(&path, "it is not UTF-8 text".to_string()).into());
        };
        Document::parse(&text).map_err(|why| invalid(&path, why).into())
    }

    /// Replaces global.toml with `document`, which must check and be no
    /// larger than lunar reads ([`Document::writable`]). Needs the lock
    /// held alone ([`Store::exclusive`]).
    pub fn save(&self, document: &Document) -> Result<()> {
        self.save_within(document, LIMIT)
    }

    /// [`Store::save`] with `limit` for the most that lunar reads.
    pub(crate) fn save_within(&self, document: &Document, limit: u64) -> Result<()> {
        let text = document.writable_within(limit)?;
        let name = format!(".{FILE}.{}", std::process::id());
        let staging = tree::child_path(&self.handle, &name);
        let _ = std::fs::remove_file(&staging);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(tree::no_follow())
            .open(&staging)
            .with_context(|| format!("cannot create {}", self.dir.join(&name).display()))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("cannot write {}", self.dir.join(&name).display()))?;
        drop(file);
        std::fs::rename(&staging, tree::child_path(&self.handle, FILE))
            .with_context(|| format!("cannot replace {}", self.path().display()))
    }
}

/// `config.invalid` for global.toml at `path`, for `why`.
fn invalid(path: &Path, why: String) -> ConfigError {
    ConfigError::new(format!("{} is not lunar's: {why}", path.display()))
        .with_code("config.invalid")
        .with_hint("global.toml is written by `lunar vendor add --global`, `update --global` and `remove --global` only; restore it, or remove it and add the global vendors again")
        .with_next("lunar vendor show --global")
}

#[cfg(test)]
mod tests;
