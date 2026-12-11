// SPDX-License-Identifier: Apache-2.0
//! The Kconfig symbols a kernel tree defines.
//!
//! Only names are read: every `config` and `menuconfig` entry of every file
//! whose name starts with `Kconfig`, plus whether the entry has
//! dependencies (`depends on` in the entry, or an enclosing `if` block or
//! `menu` with `depends on`). Nothing else of the Kconfig language is
//! interpreted. The vendor checker uses it for kernel symbol references and
//! `select` targets; the device gap report uses it for missing symbols.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::build::index::cat_files;
use crate::infra::git;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelSymbols {
    /// Symbol name (without `CONFIG_`) to whether any of its definitions has
    /// dependencies.
    symbols: BTreeMap<String, bool>,
    /// Where the symbols were read from, for messages.
    pub origin: String,
}

impl KernelSymbols {
    pub fn contains(&self, symbol: &str) -> bool {
        self.symbols.contains_key(symbol)
    }

    /// Whether `symbol` is defined and one of its definitions depends on
    /// something.
    pub fn has_depends(&self, symbol: &str) -> bool {
        self.symbols.get(symbol).copied().unwrap_or(false)
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Adds the symbols defined in one Kconfig file.
    pub fn scan(&mut self, text: &str) {
        // Each open block (`if`, `menu`, `choice`) and whether it carries a
        // dependency.
        let mut blocks: Vec<bool> = Vec::new();
        // The entry being read: its name, or the block being opened.
        enum Entry {
            None,
            Symbol(String),
            Menu,
        }
        let mut entry = Entry::None;
        let mut entry_depends = false;
        let finish = |entry: &mut Entry,
                      entry_depends: &mut bool,
                      blocks: &mut Vec<bool>,
                      symbols: &mut BTreeMap<String, bool>| {
            match std::mem::replace(entry, Entry::None) {
                Entry::Symbol(name) => {
                    let depends = *entry_depends || blocks.iter().any(|b| *b);
                    let known = symbols.entry(name).or_insert(false);
                    *known |= depends;
                }
                Entry::Menu => blocks.push(*entry_depends),
                Entry::None => {}
            }
            *entry_depends = false;
        };
        // Inside help text: `Some(None)` before its first line, then the
        // indentation of that line; the text ends at a less indented line.
        let mut help: Option<Option<usize>> = None;
        for raw in text.lines() {
            let line = raw.trim_end();
            let trimmed = line.trim_start();
            if let Some(text_indent) = help {
                if trimmed.is_empty() {
                    continue;
                }
                let indent = indentation(line);
                match text_indent {
                    None => {
                        help = Some(Some(indent));
                        continue;
                    }
                    Some(text_indent) if indent >= text_indent => continue,
                    Some(_) => help = None,
                }
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut words = trimmed.split_whitespace();
            let keyword = words.next().unwrap_or_default();
            match keyword {
                "config" | "menuconfig" => {
                    finish(
                        &mut entry,
                        &mut entry_depends,
                        &mut blocks,
                        &mut self.symbols,
                    );
                    if let Some(name) = words.next() {
                        entry = Entry::Symbol(name.to_string());
                    }
                }
                "menu" | "choice" => {
                    finish(
                        &mut entry,
                        &mut entry_depends,
                        &mut blocks,
                        &mut self.symbols,
                    );
                    entry = Entry::Menu;
                }
                "if" => {
                    finish(
                        &mut entry,
                        &mut entry_depends,
                        &mut blocks,
                        &mut self.symbols,
                    );
                    blocks.push(true);
                }
                "endmenu" | "endchoice" | "endif" => {
                    finish(
                        &mut entry,
                        &mut entry_depends,
                        &mut blocks,
                        &mut self.symbols,
                    );
                    blocks.pop();
                }
                "source" | "rsource" | "osource" | "orsource" | "comment" | "mainmenu" => {
                    finish(
                        &mut entry,
                        &mut entry_depends,
                        &mut blocks,
                        &mut self.symbols,
                    );
                }
                "depends" => entry_depends = true,
                "help" | "---help---" => help = Some(None),
                _ => {}
            }
        }
        finish(
            &mut entry,
            &mut entry_depends,
            &mut blocks,
            &mut self.symbols,
        );
    }

    /// Reads every `Kconfig*` file below `root`.
    pub fn from_dir(root: &Path) -> Result<Self> {
        let mut symbols = KernelSymbols {
            origin: root.display().to_string(),
            ..Default::default()
        };
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries =
                fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?;
            for entry in entries {
                let entry = entry.with_context(|| format!("cannot read {}", dir.display()))?;
                let kind = entry.file_type()?;
                let name = entry.file_name();
                if kind.is_dir() {
                    if name != ".git" {
                        stack.push(entry.path());
                    }
                } else if kind.is_file() && is_kconfig_name(&name.to_string_lossy()) {
                    let bytes = fs::read(entry.path())
                        .with_context(|| format!("cannot read {}", entry.path().display()))?;
                    symbols.scan(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        Ok(symbols)
    }

    /// Reads every `Kconfig*` file of `commit` in the git repository `repo`
    /// (bare or not), without checking anything out.
    pub fn from_commit(tmp: &Path, repo: &Path, commit: &str) -> Result<Self> {
        let repo_str = repo.to_string_lossy();
        let listing = git::run(
            tmp,
            &[
                "--git-dir",
                &repo_str,
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                commit,
                "--",
            ],
        )
        .with_context(|| format!("cannot list the files of {commit} in {}", repo.display()))?;
        let paths: Vec<String> = listing
            .split('\0')
            .filter(|path| {
                let name = path.rsplit('/').next().unwrap_or(path);
                !path.is_empty() && is_kconfig_name(name)
            })
            .map(str::to_string)
            .collect();
        let mut symbols = KernelSymbols {
            origin: format!("{} at {commit}", repo.display()),
            ..Default::default()
        };
        for bytes in cat_files(tmp, repo, commit, &paths)?.values() {
            symbols.scan(&String::from_utf8_lossy(bytes));
        }
        Ok(symbols)
    }
}

/// The indentation of `line` in columns, a tab counting to the next
/// multiple of 8.
fn indentation(line: &str) -> usize {
    let mut column = 0;
    for c in line.chars() {
        match c {
            ' ' => column += 1,
            '\t' => column = (column / 8 + 1) * 8,
            _ => break,
        }
    }
    column
}

fn is_kconfig_name(name: &str) -> bool {
    name.starts_with("Kconfig")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_names_and_their_dependencies_are_collected() {
        let mut symbols = KernelSymbols::default();
        symbols.scan(
            "config PLAIN\n\tbool \"x\"\n\thelp\n\t  config NOT_A_SYMBOL in help\n\n\
             config DEP\n\tbool\n\tdepends on PLAIN\n\
             menuconfig MENU\n\ttristate \"m\"\n\
             if MENU\nconfig INSIDE_IF\n\tbool\nendif\n\
             menu \"Stuff\"\n\tdepends on X\nconfig IN_MENU\n\tbool\nendmenu\n\
             menu \"Free\"\nconfig FREE\n\tbool\nendmenu\n\
             choice\n\tprompt \"c\"\nconfig CHOICE_A\n\tbool \"a\"\nendchoice\n",
        );
        for name in [
            "PLAIN",
            "DEP",
            "MENU",
            "INSIDE_IF",
            "IN_MENU",
            "FREE",
            "CHOICE_A",
        ] {
            assert!(symbols.contains(name), "{name}");
        }
        assert!(!symbols.contains("NOT_A_SYMBOL"));
        assert!(symbols.has_depends("DEP") && symbols.has_depends("INSIDE_IF"));
        assert!(symbols.has_depends("IN_MENU"));
        assert!(!symbols.has_depends("PLAIN") && !symbols.has_depends("FREE"));
        assert!(!symbols.has_depends("CHOICE_A") && !symbols.has_depends("MENU"));
        assert_eq!(symbols.len(), 7);
    }
}
