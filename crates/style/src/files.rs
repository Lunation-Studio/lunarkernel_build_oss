// SPDX-License-Identifier: Apache-2.0
//! Deterministic file discovery and repository-local exclusions.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::Options;

const CONFIG: &str = ".lunar-style.toml";
/// The tombi configuration whose `[files] exclude` lists the TOML files that neither tombi nor
/// lunar-style formats (`Cargo.toml`, the build directory), so the list is written once.
const TOMBI_CONFIG: &str = "tombi.toml";
/// Without a `[files] exclude` in `tombi.toml`: Cargo manifests are excluded, and the
/// directories named here are skipped at any depth.
const DEFAULT_EXCLUDE: &str = "**/Cargo.toml";
const DEFAULT_SKIPPED_DIRS: &[&str] = &[".git", "target"];
/// With a `[files] exclude` in `tombi.toml`, only that list applies besides `.git`.
const SKIPPED_DIRS: &[&str] = &[".git"];

/// A discovered input with its repository's style policy applied.
#[derive(Clone, Debug)]
pub struct Input {
    pub path: PathBuf,
    pub options: Options,
}

/// Distinguish configuration failures (exit 4) from filesystem failures (exit 1).
#[derive(Debug)]
pub struct DiscoveryError {
    pub configuration: bool,
    pub error: anyhow::Error,
}

impl From<anyhow::Error> for DiscoveryError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            configuration: false,
            error,
        }
    }
}

/// Find input files, deduplicating canonical paths and skipping directory links.
/// An empty list means the current directory. The exclusions of `tombi.toml` (or,
/// without them, the built-in ones) and of `.lunar-style.toml` also apply to
/// explicit file arguments, and so does the tool's own configuration.
pub fn discover(paths: &[PathBuf]) -> std::result::Result<Vec<PathBuf>, DiscoveryError> {
    Ok(discover_with_options(paths)?
        .into_iter()
        .map(|input| input.path)
        .collect())
}

/// Discover inputs and resolve their style policy from configuration.
pub fn discover_with_options(paths: &[PathBuf]) -> std::result::Result<Vec<Input>, DiscoveryError> {
    let paths = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };
    let mut candidates = BTreeMap::new();
    let mut configurations = BTreeMap::new();
    for path in paths {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot access {}", path.display()))?;
        let root = repository_root(&path);
        if !configurations.contains_key(&root) {
            let configuration = Configuration::read(&root).map_err(|error| DiscoveryError {
                configuration: true,
                error,
            })?;
            configurations.insert(root.clone(), configuration);
        }
        visit(&path, &root, &configurations[&root], &mut candidates)?;
    }
    Ok(candidates
        .into_iter()
        .map(|(path, options)| Input { path, options })
        .collect())
}

fn repository_root(path: &Path) -> PathBuf {
    let start = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    if let Some(root) = start.ancestors().find(|dir| dir.join(".git").exists()) {
        return root.to_path_buf();
    }
    start
        .ancestors()
        .find(|dir| dir.join(CONFIG).exists())
        .unwrap_or(start)
        .to_path_buf()
}

struct Configuration {
    exclude: Vec<Glob>,
    /// The directories that an `exclude` glob `<directory>/**` covers entirely.
    exclude_dirs: Vec<Glob>,
    /// Directory names that are skipped at any depth.
    skipped_dirs: &'static [&'static str],
    keep_order_files: Vec<Glob>,
    keep_order_keys: Vec<String>,
    inline_array_keys: Vec<String>,
    align_max_padding: usize,
}

impl Configuration {
    fn read(root: &Path) -> Result<Self> {
        let defaults = Options::default();
        let mut configuration = Self {
            exclude: Vec::new(),
            exclude_dirs: Vec::new(),
            skipped_dirs: SKIPPED_DIRS,
            keep_order_files: vec![Glob::parse("**/config.toml")?],
            keep_order_keys: defaults.keep_order_keys,
            inline_array_keys: defaults.inline_array_keys,
            align_max_padding: defaults.align_max_padding,
        };
        if !configuration.add_tombi_exclusions(root)? {
            configuration.exclude.push(Glob::parse(DEFAULT_EXCLUDE)?);
            configuration.skipped_dirs = DEFAULT_SKIPPED_DIRS;
        }
        let path = root.join(CONFIG);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(configuration),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let table: toml::Table = text
            .parse()
            .with_context(|| format!("invalid configuration {}", path.display()))?;
        ensure!(
            table.keys().all(|key| matches!(
                key.as_str(),
                "exclude"
                    | "keep_order_files"
                    | "keep_order_keys"
                    | "inline_array_keys"
                    | "align_max_padding"
            )),
            "{}: unknown configuration key",
            path.display()
        );
        if let Some(value) = table.get("align_max_padding") {
            configuration.align_max_padding = value
                .as_integer()
                .and_then(|value| usize::try_from(value).ok())
                .context("configuration align_max_padding must be a nonnegative integer")?;
        }
        for setting in [
            "exclude",
            "keep_order_files",
            "keep_order_keys",
            "inline_array_keys",
        ] {
            let Some(value) = table.get(setting) else {
                continue;
            };
            let strings = value
                .as_array()
                .with_context(|| format!("configuration {setting} must be an array of strings"))?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(String::from)
                        .with_context(|| format!("configuration {setting} must contain strings"))
                })
                .collect::<Result<Vec<_>>>()?;
            if setting == "keep_order_keys" {
                configuration.keep_order_keys = strings;
            } else if setting == "inline_array_keys" {
                configuration.inline_array_keys = strings;
            } else {
                if setting == "exclude" {
                    configuration.add_exclusions(&path, setting, &strings)?;
                } else {
                    configuration.keep_order_files = strings
                        .iter()
                        .map(|pattern| {
                            Glob::parse(pattern).with_context(|| {
                                format!("{}: {setting}: {pattern}", path.display())
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                }
            }
        }
        Ok(configuration)
    }

    /// The `[files] exclude` globs of the repository's `tombi.toml`; false when it has none.
    fn add_tombi_exclusions(&mut self, root: &Path) -> Result<bool> {
        let path = root.join(TOMBI_CONFIG);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let table: toml::Table = text
            .parse()
            .with_context(|| format!("invalid configuration {}", path.display()))?;
        let Some(files) = table.get("files") else {
            return Ok(false);
        };
        let Some(exclude) = files
            .as_table()
            .with_context(|| format!("{}: files must be a table", path.display()))?
            .get("exclude")
        else {
            return Ok(false);
        };
        let strings = exclude
            .as_array()
            .and_then(|values| {
                values
                    .iter()
                    .map(|value| value.as_str().map(String::from))
                    .collect::<Option<Vec<_>>>()
            })
            .with_context(|| {
                format!(
                    "{}: files.exclude must be an array of strings",
                    path.display()
                )
            })?;
        self.add_exclusions(&path, "files.exclude", &strings)?;
        Ok(true)
    }

    fn add_exclusions(&mut self, path: &Path, setting: &str, patterns: &[String]) -> Result<()> {
        for pattern in patterns {
            let context = || format!("{}: {setting}: {pattern}", path.display());
            self.exclude
                .push(Glob::parse(pattern).with_context(context)?);
            if let Some(directory) = pattern.strip_suffix("/**") {
                self.exclude_dirs
                    .push(Glob::parse(directory).with_context(context)?);
            }
        }
        Ok(())
    }

    fn skips(&self, name: &std::ffi::OsStr) -> bool {
        self.skipped_dirs.iter().any(|skipped| name == *skipped)
    }

    fn excludes(&self, name: &str, directory: bool) -> bool {
        self.exclude.iter().any(|pattern| pattern.matches(name))
            || directory
                && self
                    .exclude_dirs
                    .iter()
                    .any(|pattern| pattern.matches(name))
    }
}

fn visit(
    path: &Path,
    root: &Path,
    configuration: &Configuration,
    files: &mut BTreeMap<PathBuf, Options>,
) -> Result<()> {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let name = relative.to_string_lossy().replace('\\', "/");
    if path == root.join(CONFIG)
        || relative.components().any(
            |component| matches!(component, Component::Normal(name) if configuration.skips(name)),
        )
        || path
            .file_name()
            .is_some_and(|name| configuration.skips(name))
        || configuration.excludes(&name, false)
    {
        return Ok(());
    }
    let metadata = fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    if metadata.is_dir() && configuration.excludes(&name, true) {
        return Ok(());
    }
    if !metadata.is_dir() {
        ensure!(
            metadata.is_file(),
            "{} is not a regular file",
            path.display()
        );
        files.insert(
            path.to_path_buf(),
            Options {
                keep_order: configuration
                    .keep_order_files
                    .iter()
                    .any(|pattern| pattern.matches(&name)),
                keep_order_keys: configuration.keep_order_keys.clone(),
                inline_array_keys: configuration.inline_array_keys.clone(),
                align_max_padding: configuration.align_max_padding,
            },
        );
        return Ok(());
    }
    let mut entries = fs::read_dir(path)
        .with_context(|| format!("cannot list {}", path.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if configuration.skips(&entry.file_name()) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() || entry.path().extension().is_some_and(|ext| ext == "toml") {
            visit(&entry.path(), root, configuration, files)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Token {
    Literal(char),
    Any,
    Star,
    Recursive,
    Directories,
    Class {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
}

/// A path glob relative to a repository root: `*` and `?` stay within one
/// path component, `**` crosses directories, `[a-z]` and `[!a-z]` are
/// character classes and a backslash escapes the next character.
#[derive(Debug)]
pub struct Glob(Vec<Token>);

impl Glob {
    pub fn parse(pattern: &str) -> Result<Self> {
        ensure!(!pattern.is_empty(), "empty exclusion glob");
        ensure!(
            !Path::new(pattern).is_absolute()
                && !Path::new(pattern)
                    .components()
                    .any(|part| matches!(part, Component::ParentDir)),
            "exclusion globs must be relative to the repository root"
        );
        let mut chars = pattern.chars().peekable();
        let mut tokens = Vec::new();
        while let Some(ch) = chars.next() {
            tokens.push(match ch {
                '*' if chars.peek() == Some(&'*') => {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        Token::Directories
                    } else {
                        Token::Recursive
                    }
                }
                '*' => Token::Star,
                '?' => Token::Any,
                '[' => {
                    let negated = matches!(chars.peek(), Some('!' | '^'));
                    if negated {
                        chars.next();
                    }
                    let mut ranges = Vec::new();
                    loop {
                        let first = chars.next().context("unclosed glob character class")?;
                        if first == ']' {
                            break;
                        }
                        let last = if chars.peek() == Some(&'-') {
                            chars.next();
                            chars.next().context("incomplete glob character range")?
                        } else {
                            first
                        };
                        ensure!(first <= last && last != ']', "invalid glob character range");
                        ranges.push((first, last));
                    }
                    ensure!(!ranges.is_empty(), "empty glob character class");
                    Token::Class { ranges, negated }
                }
                '\\' => Token::Literal(chars.next().context("unfinished glob escape")?),
                ']' => bail!("unmatched glob character class delimiter"),
                _ => Token::Literal(ch),
            });
        }
        Ok(Self(tokens))
    }

    pub fn matches(&self, path: &str) -> bool {
        let chars: Vec<_> = path.chars().collect();
        let mut previous = vec![false; chars.len() + 1];
        previous[0] = true;
        for token in &self.0 {
            let mut next = vec![false; chars.len() + 1];
            match token {
                Token::Star | Token::Recursive | Token::Directories => {
                    let mut reachable = false;
                    for index in 0..=chars.len() {
                        reachable |= previous[index];
                        if matches!(token, Token::Directories) {
                            next[index] = previous[index]
                                || reachable && index > 0 && chars[index - 1] == '/';
                        } else {
                            next[index] = reachable;
                        }
                        if matches!(token, Token::Star)
                            && index < chars.len()
                            && chars[index] == '/'
                        {
                            reachable = false;
                        }
                    }
                }
                _ => {
                    for (index, ch) in chars.iter().enumerate() {
                        let matched = match token {
                            Token::Literal(expected) => ch == expected,
                            Token::Any => *ch != '/',
                            Token::Class { ranges, negated } => {
                                *ch != '/'
                                    && ranges.iter().any(|(start, end)| start <= ch && ch <= end)
                                        != *negated
                            }
                            _ => unreachable!(),
                        };
                        next[index + 1] = previous[index] && matched;
                    }
                }
            }
            previous = next;
        }
        previous[chars.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::Glob;

    #[test]
    fn globs_match_components_and_recursive_directories() {
        for (pattern, yes, no) in [
            ("**/Cargo.toml", "Cargo.toml", "Cargo.toml.bak"),
            (
                "**/Cargo.toml",
                "crates/x/Cargo.toml",
                "crates/x/cargo.toml",
            ),
            ("generated/**/*.toml", "generated/a.toml", "other/a.toml"),
            (
                "generated/**/*.toml",
                "generated/a/b.toml",
                "a/generated/b.toml",
            ),
            ("a/*.toml", "a/b.toml", "a/b/c.toml"),
            ("a/?.toml", "a/b.toml", "a/bb.toml"),
            ("[a-c][!0-9].toml", "bz.toml", "b1.toml"),
            ("a/**", "a/b/c.toml", "b/a/c.toml"),
            ("literal\\?.toml", "literal?.toml", "literalx.toml"),
        ] {
            let glob = Glob::parse(pattern).unwrap();
            assert!(glob.matches(yes), "{pattern}: {yes}");
            assert!(!glob.matches(no), "{pattern}: {no}");
        }
    }

    #[test]
    fn malformed_globs_are_configuration_errors() {
        for pattern in [
            "",
            "[",
            "[]",
            "[z-a]",
            "a\\",
            "a]",
            "/absolute",
            "../outside",
        ] {
            assert!(Glob::parse(pattern).is_err(), "{pattern}");
        }
    }
}
