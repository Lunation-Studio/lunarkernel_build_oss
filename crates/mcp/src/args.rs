// SPDX-License-Identifier: Apache-2.0
//! The arguments of a tool call, checked before anything runs: every value
//! that ends up on a lunar command line passes one of these checks, and a
//! key that the tool does not take is an error.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// A refused argument: `cli.argument_invalid`, which the model can fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError(pub String);

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The most items of an array argument.
pub const ARRAY_LIMIT: usize = 256;

fn too_many(key: &str) -> ArgError {
    ArgError(format!("{key}: at most {ARRAY_LIMIT} items"))
}

/// Whether `value` may name a profile, feature, device, branch, subject,
/// section or job: letters, digits and `._+/@-`, starting with a letter or
/// digit, without a `..` part, at most 200 bytes.
pub fn is_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    value.len() <= 200
        && first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || "._+/@-".contains(c))
        && !value.split('/').any(|part| part == "..")
}

/// The arguments of one call, as the client sent them.
pub struct Args {
    map: Map<String, Value>,
    used: BTreeSet<String>,
}

impl Args {
    pub fn new(map: Option<Map<String, Value>>) -> Self {
        Self {
            map: map.unwrap_or_default(),
            used: BTreeSet::new(),
        }
    }

    /// The value of `key`, `None` when it is missing or `null`.
    fn take(&mut self, key: &str) -> Option<&Value> {
        self.used.insert(key.to_string());
        self.map.get(key).filter(|v| !v.is_null())
    }

    /// An ID ([`is_id`]); an error when `required` and missing.
    pub fn id(&mut self, key: &str, required: bool) -> Result<Option<String>, ArgError> {
        match self.take(key) {
            None if required => Err(ArgError(format!("{key}: required"))),
            None => Ok(None),
            Some(Value::String(s)) if is_id(s) => Ok(Some(s.clone())),
            Some(Value::String(s)) => Err(ArgError(format!(
                "{key}: {s:?} is not a valid name (letters, digits and ._+/@-, starting with a letter or digit, no .. part)"
            ))),
            Some(_) => Err(ArgError(format!("{key}: must be a string"))),
        }
    }

    /// A required ID.
    pub fn required_id(&mut self, key: &str) -> Result<String, ArgError> {
        Ok(self.id(key, true)?.unwrap_or_default())
    }

    /// An array of IDs; empty when missing.
    pub fn ids(&mut self, key: &str) -> Result<Vec<String>, ArgError> {
        match self.take(key) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) if items.len() > ARRAY_LIMIT => Err(too_many(key)),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    Value::String(s) if is_id(s) => Ok(s.clone()),
                    _ => Err(ArgError(format!(
                        "{key}: every item must be a valid name (letters, digits and ._+/@-, starting with a letter or digit, no .. part)"
                    ))),
                })
                .collect(),
            Some(_) => Err(ArgError(format!("{key}: must be an array of strings"))),
        }
    }

    pub fn flag(&mut self, key: &str) -> Result<Option<bool>, ArgError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(ArgError(format!("{key}: must be true or false"))),
        }
    }

    /// An integer in `min..=max`.
    pub fn number(&mut self, key: &str, min: u64, max: u64) -> Result<Option<u64>, ArgError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Number(n)) => match n.as_u64() {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(ArgError(format!(
                    "{key}: must be an integer from {min} to {max}"
                ))),
            },
            Some(_) => Err(ArgError(format!("{key}: must be an integer"))),
        }
    }

    /// One of `choices`.
    pub fn choice(&mut self, key: &str, choices: &[&str]) -> Result<Option<String>, ArgError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::String(s)) if choices.contains(&s.as_str()) => Ok(Some(s.clone())),
            Some(_) => Err(ArgError(format!(
                "{key}: must be one of {}",
                choices.join(", ")
            ))),
        }
    }

    /// Free text that never reaches a command line (a search string), at
    /// most `max` bytes.
    pub fn text(&mut self, key: &str, max: usize) -> Result<Option<String>, ArgError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::String(s)) if s.len() <= max => Ok(Some(s.clone())),
            Some(Value::String(_)) => Err(ArgError(format!("{key}: longer than {max} bytes"))),
            Some(_) => Err(ArgError(format!("{key}: must be a string"))),
        }
    }

    /// A repository URL in the form trust.toml stores (`host[:port]/path`),
    /// normalized as `lunar trust add` normalizes it: a full https://,
    /// ssh:// or `user@host:path` URL, or that form already.
    pub fn url(&mut self, key: &str) -> Result<String, ArgError> {
        use lunar_core::config::trust;
        let text = match self.take(key) {
            None => return Err(ArgError(format!("{key}: required"))),
            Some(Value::String(s)) if s.len() <= 2000 => s.clone(),
            Some(Value::String(_)) => {
                return Err(ArgError(format!("{key}: longer than 2000 bytes")));
            }
            Some(_) => return Err(ArgError(format!("{key}: must be a string"))),
        };
        let parsed = if text.contains("://") || text.contains('@') {
            trust::normalize(&text)
        } else {
            trust::parse_normalized(&text)
        };
        // What lunar gets is the stored form, which it parses again: a URL
        // whose stored form it would refuse fails here, before the user is
        // asked. A host never starts with '-'; checked again, since the
        // value is a positional argument of lunar.
        let stored = parsed.and_then(|url| match trust::parse_normalized(&url) {
            Ok(again) if again == url && !url.starts_with('-') => Ok(url),
            _ => Err("has no stored form that lunar takes back".to_string()),
        });
        // The text may hold a password or a token anywhere: the error
        // neither repeats it nor gives a reason that quotes it.
        stored.map_err(|_| {
            ArgError(format!(
                "{key}: not an accepted repository URL (https://host/path, ssh://host/path, user@host:path or host/path, without a password, query or fragment); the value is not repeated, since it may hold a secret"
            ))
        })
    }

    /// Paths below a rendered tree (`render`'s `paths`): relative, without
    /// `..`, never on a command line.
    pub fn relative_paths(&mut self, key: &str) -> Result<Vec<String>, ArgError> {
        match self.take(key) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) if items.len() > ARRAY_LIMIT => Err(too_many(key)),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    Value::String(s)
                        if !s.is_empty()
                            && s.len() <= 400
                            && !s.starts_with('/')
                            && !s.split('/').any(|part| part == "..") =>
                    {
                        Ok(s.clone())
                    }
                    _ => Err(ArgError(format!(
                        "{key}: every item must be a relative path without .."
                    ))),
                })
                .collect(),
            Some(_) => Err(ArgError(format!("{key}: must be an array of strings"))),
        }
    }

    /// An existing directory, relative paths below `root` (else the current
    /// directory), returned absolute.
    pub fn dir(&mut self, key: &str, root: Option<&Path>) -> Result<Option<PathBuf>, ArgError> {
        let text = match self.take(key) {
            None => return Ok(None),
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(_) => return Err(ArgError(format!("{key}: must be a directory path"))),
        };
        existing_dir(key, &text, root).map(Some)
    }

    /// Vendor working trees, as `--vendor-dir` takes them: each `[ID=]DIR`,
    /// `ID` a vendor ID, `DIR` an existing directory ([`Args::dir`]). A
    /// string or, when `many`, an array of strings; returned as
    /// `[ID=]<absolute directory>`.
    pub fn vendor_dirs(
        &mut self,
        key: &str,
        root: Option<&Path>,
        many: bool,
    ) -> Result<Vec<String>, ArgError> {
        let items: Vec<String> = match self.take(key) {
            None => return Ok(Vec::new()),
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) if many && items.len() > ARRAY_LIMIT => {
                return Err(too_many(key));
            }
            Some(Value::Array(items)) if many => items
                .iter()
                .map(|item| match item {
                    Value::String(s) => Ok(s.clone()),
                    _ => Err(ArgError(format!("{key}: every item must be a string"))),
                })
                .collect::<Result<_, _>>()?,
            Some(_) if many => {
                return Err(ArgError(format!(
                    "{key}: must be a directory or an array of them"
                )));
            }
            Some(_) => return Err(ArgError(format!("{key}: must be a directory path"))),
        };
        items
            .iter()
            .map(|item| {
                let (id, dir) = match item.split_once('=') {
                    Some((id, dir)) if lunar_core::build::vendor_manifest::is_vendor_id(id) => {
                        (Some(id), dir)
                    }
                    _ => (None, item.as_str()),
                };
                if dir.is_empty() {
                    return Err(ArgError(format!("{key}: must be a directory path")));
                }
                let dir = existing_dir(key, dir, root)?;
                Ok(match id {
                    Some(id) => format!("{id}={}", dir.display()),
                    None => dir.display().to_string(),
                })
            })
            .collect()
    }

    /// Fails on a key that no getter asked for.
    pub fn finish(self) -> Result<(), ArgError> {
        let unknown: Vec<_> = self
            .map
            .keys()
            .filter(|k| !self.used.contains(*k))
            .cloned()
            .collect();
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(ArgError(format!("unknown argument {}", unknown.join(", "))))
        }
    }
}

/// `text` as an existing directory, relative to `root` (else the current
/// directory), made absolute.
fn existing_dir(key: &str, text: &str, root: Option<&Path>) -> Result<PathBuf, ArgError> {
    let path = Path::new(text);
    let path = match (path.is_absolute(), root) {
        (true, _) => path.to_path_buf(),
        (false, Some(root)) => root.join(path),
        (false, None) => {
            std::path::absolute(path).map_err(|err| ArgError(format!("{key}: {text}: {err}")))?
        }
    };
    if !path.is_dir() {
        return Err(ArgError(format!(
            "{key}: {} is not an existing directory",
            path.display()
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        for good in [
            "E-REL",
            "tool.missing",
            "test/x",
            "gki-android16-6.12+walt",
            "sched/walt",
            "a@b",
        ] {
            assert!(is_id(good), "{good}");
        }
        for bad in [
            "", "-x", "a/../b", "..", "../a", "a b", "a;b", "/abs", ".hidden", "a\nb",
        ] {
            assert!(!is_id(bad), "{bad}");
        }
        assert!(!is_id(&"a".repeat(201)));
    }

    #[test]
    fn unknown_keys_fail() {
        let map = serde_json::json!({"profile": "a", "extra": 1});
        let mut args = Args::new(map.as_object().cloned());
        assert_eq!(args.id("profile", true).unwrap().as_deref(), Some("a"));
        assert_eq!(args.finish().unwrap_err().0, "unknown argument extra");
    }

    #[test]
    fn typed_values() {
        let map = serde_json::json!({
            "n": 3, "big": 99, "b": true, "c": "full", "list": ["a", "b"], "bad": ["-x"],
            "paths": ["fs/a.c"], "up": ["../x"], "none": null
        });
        let mut args = Args::new(map.as_object().cloned());
        assert_eq!(args.number("n", 1, 10).unwrap(), Some(3));
        assert!(args.number("big", 1, 10).is_err());
        assert_eq!(args.flag("b").unwrap(), Some(true));
        assert_eq!(
            args.choice("c", &["summary", "full"]).unwrap().as_deref(),
            Some("full")
        );
        assert_eq!(args.ids("list").unwrap(), ["a", "b"]);
        assert!(args.ids("bad").is_err());
        assert_eq!(args.relative_paths("paths").unwrap(), ["fs/a.c"]);
        assert!(args.relative_paths("up").is_err());
        assert_eq!(args.id("none", false).unwrap(), None);
        assert!(args.id("missing", true).is_err());
        args.finish().unwrap();
    }

    #[test]
    fn urls() {
        let map = serde_json::json!({
            "ssh": "git@github.com:Org/Repo.git", "https": "https://GitHub.com/Org/Repo/",
            "stored": "github.com/Org/Repo", "file": "file:///tmp/x", "user": "https://u@h.com/x",
            "stored_git": "github.com/Org/Repo.git", "num": 3, "dash": "-x/y",
            "double": "https://github.com/Org/Repo.git.git",
            "secret": "https://name:hunter2@github.com/Org/Repo?token=abc",
            "query": "github.com/Org/Repo?private_token=abc",
            "fragment": "github.com/Org/Repo#access_token=abc",
            "path": "https://github.com/abc/../Repo?x"
        });
        let mut args = Args::new(map.as_object().cloned());
        assert_eq!(args.url("ssh").unwrap(), "github.com/Org/Repo");
        assert_eq!(args.url("https").unwrap(), "github.com/Org/Repo");
        assert_eq!(args.url("stored").unwrap(), "github.com/Org/Repo");
        assert!(args.url("file").is_err());
        assert!(args.url("user").is_err());
        assert!(args.url("stored_git").is_err());
        assert!(args.url("num").is_err());
        assert!(args.url("dash").is_err());
        assert!(args.url("missing").is_err());
        assert!(args.url("double").is_err());
        for key in ["secret", "query", "fragment", "path"] {
            let why = args.url(key).unwrap_err().0;
            assert!(!why.contains("hunter2") && !why.contains("abc"), "{why}");
        }
        args.finish().unwrap();
    }

    #[test]
    fn vendor_dirs() {
        let root = std::env::temp_dir();
        let map = serde_json::json!({
            "one": ".", "many": [".", "lunar-plugins=."], "odd": "a=b=.",
            "missing": "no/such/dir", "empty": "lunar=", "list": ["."], "num": 3
        });
        let mut args = Args::new(map.as_object().cloned());
        let here = root.join(".").display().to_string();
        assert_eq!(
            args.vendor_dirs("one", Some(&root), false).unwrap(),
            std::slice::from_ref(&here)
        );
        assert_eq!(
            args.vendor_dirs("many", Some(&root), true).unwrap(),
            [here.clone(), format!("lunar-plugins={here}")]
        );
        // The ID "a", then the directory "b=.", which does not exist.
        assert!(args.vendor_dirs("odd", Some(&root), true).is_err());
        assert!(args.vendor_dirs("missing", Some(&root), true).is_err());
        assert!(args.vendor_dirs("empty", Some(&root), true).is_err());
        assert!(args.vendor_dirs("list", Some(&root), false).is_err());
        assert!(args.vendor_dirs("num", Some(&root), true).is_err());
        args.finish().unwrap();
    }
}
