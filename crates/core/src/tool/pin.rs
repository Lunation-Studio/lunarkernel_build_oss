// SPDX-License-Identifier: Apache-2.0
//! The pin of `lunar.lock [lunar]` and `lunar.toml [tool] url` as
//! `lunar tool install` and the hand-over to an installed lunar read them:
//! each file as plain TOML, taking those keys only. Both exist for a lunar
//! that differs from the pinned one, which may not read the rest of the
//! project's files, so neither loads the project.

use std::fs;
use std::io;
use std::path::Path;

use crate::config::PROJECT_FILE;
use crate::config::lock::LOCK_FILE;
use crate::infra::error::{ConfigError, location};

use super::Identity;

/// `lunar.lock [lunar]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub version: String,
    pub commit: String,
    /// `url` as written; lunar's own build repository when absent.
    pub url: Option<String>,
}

impl Pin {
    /// Whether `running` is the pinned lunar: the same version and commit,
    /// built from a clean tree.
    pub fn is(&self, running: &Identity) -> bool {
        !running.dirty
            && running.commit.as_deref() == Some(self.commit.as_str())
            && running.version == self.version
    }
}

/// Whether `value` is a full commit as lunar writes it: 40 lowercase hex
/// digits.
pub fn is_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn invalid(file: &str, key: Option<&str>, problem: String) -> ConfigError {
    ConfigError::new(problem).with_at(location(file, None, key))
}

/// `path` parsed as a TOML table; `None` when the file does not exist.
fn table(root: &Path, file: &str) -> Result<Option<toml::Table>, ConfigError> {
    let text = match fs::read_to_string(root.join(file)) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(invalid(file, None, format!("{file}: cannot read: {err}"))),
    };
    text.parse::<toml::Table>().map(Some).map_err(|err| {
        invalid(
            file,
            None,
            format!("{file}: {}", err.to_string().trim_end()),
        )
    })
}

/// `[lunar]` of lunar.lock below `root`; `None` without a lock or without
/// the table. A table of another shape is `config.invalid`.
pub fn read_lock(root: &Path) -> Result<Option<Pin>, ConfigError> {
    let Some(lock) = table(root, LOCK_FILE)? else {
        return Ok(None);
    };
    let Some(value) = lock.get("lunar") else {
        return Ok(None);
    };
    let bad = |problem: &str| {
        Err(invalid(
            LOCK_FILE,
            Some("lunar"),
            format!("{LOCK_FILE}: lunar: {problem}"),
        ))
    };
    let Some(table) = value.as_table() else {
        return bad("not a table");
    };
    let version = match table.get("version").and_then(|v| v.as_str()) {
        Some(version) if !version.is_empty() => version.to_string(),
        _ => return bad("version must be a non-empty string"),
    };
    let commit = match table.get("commit").and_then(|v| v.as_str()) {
        Some(commit) if is_commit(commit) => commit.to_string(),
        _ => return bad("commit must be 40 lowercase hex digits"),
    };
    let url = match table.get("url") {
        None => None,
        Some(toml::Value::String(url)) => Some(url.clone()),
        Some(_) => return bad("url must be a string"),
    };
    Ok(Some(Pin {
        version,
        commit,
        url,
    }))
}

/// `[tool] url` of lunar.toml below `root`; `None` when unset.
pub fn read_tool_url(root: &Path) -> Result<Option<String>, ConfigError> {
    let Some(config) = table(root, PROJECT_FILE)? else {
        return Ok(None);
    };
    let Some(tool) = config.get("tool") else {
        return Ok(None);
    };
    let Some(tool) = tool.as_table() else {
        return Err(invalid(
            PROJECT_FILE,
            Some("tool"),
            format!("{PROJECT_FILE}: tool must be a table"),
        ));
    };
    match tool.get("url") {
        None => Ok(None),
        Some(toml::Value::String(url)) => Ok(Some(url.clone())),
        Some(_) => Err(invalid(
            PROJECT_FILE,
            Some("tool.url"),
            format!("{PROJECT_FILE}: tool.url must be a string"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project(name: &str, lock: Option<&str>, config: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-pin-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        if let Some(lock) = lock {
            fs::write(dir.join(LOCK_FILE), lock).unwrap();
        }
        fs::write(dir.join(PROJECT_FILE), config).unwrap();
        dir
    }

    const A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";

    #[test]
    fn only_the_lunar_table_of_the_lock_is_read() {
        // Keys and tables this lunar would reject elsewhere do not matter.
        let lock = format!(
            "version = 99\nfuture = 1\n[lunar]\nversion = \"9.9.9\"\ncommit = \"{A}\"\nurl = \"https://example.com/fork\"\n[other]\nx = 1\n"
        );
        let dir = project(
            "read",
            Some(&lock),
            "[tool]\nurl = \"https://example.com/b\"\n[x]\n",
        );
        let pin = read_lock(&dir).unwrap().unwrap();
        assert_eq!(pin.version, "9.9.9");
        assert_eq!(pin.commit, A);
        assert_eq!(pin.url.as_deref(), Some("https://example.com/fork"));
        assert_eq!(
            read_tool_url(&dir).unwrap().as_deref(),
            Some("https://example.com/b")
        );
        let running = Identity::from_build("9.9.9", A, "0");
        assert!(pin.is(&running));
        assert!(!pin.is(&Identity::from_build("9.9.9", A, "1")));
        assert!(!pin.is(&Identity::from_build("9.9.8", A, "0")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_lock_or_no_table_is_no_pin_and_a_bad_table_is_an_error() {
        let dir = project("none", None, "");
        assert_eq!(read_lock(&dir).unwrap(), None);
        assert_eq!(read_tool_url(&dir).unwrap(), None);
        fs::write(dir.join(LOCK_FILE), "version = 4\n").unwrap();
        assert_eq!(read_lock(&dir).unwrap(), None);
        for bad in [
            "lunar = 1\n".to_string(),
            "[lunar]\ncommit = \"abc\"\nversion = \"1\"\n".to_string(),
            format!(
                "[lunar]\ncommit = \"{}\"\nversion = \"1\"\n",
                A.to_uppercase()
            ),
            format!("[lunar]\ncommit = \"{A}\"\nversion = \"\"\n"),
            format!("[lunar]\ncommit = \"{A}\"\nversion = \"1\"\nurl = 3\n"),
            "not toml [".to_string(),
        ] {
            fs::write(dir.join(LOCK_FILE), &bad).unwrap();
            assert!(read_lock(&dir).is_err(), "{bad}");
        }
        for bad in [
            "[tool]\nurl = 1\n",
            "tool = true\n",
            "tool = \"https://example.com/x\"\n",
        ] {
            fs::write(dir.join(PROJECT_FILE), bad).unwrap();
            assert!(read_tool_url(&dir).is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
