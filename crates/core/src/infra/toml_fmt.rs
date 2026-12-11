// SPDX-License-Identifier: Apache-2.0
//! `lunar fmt`: formats or checks TOML files the way the build repository's
//! `scripts/fmt.sh` does, without that repository: lunar-style (linked
//! into lunar), then `tombi format`, then lunar-style again. The exclusions
//! of `tombi.toml` and `.lunar-style.toml` apply, as lunar-style finds them.
//!
//! A check formats copies in a temporary tree that mirrors the files'
//! directories, with the configuration files of their ancestors (and the
//! working directory's) and a marker for each repository root, so that
//! tombi resolves the same configuration as for the files themselves; the
//! files are never written.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::infra::devtools::MISSING_TOOL_EXIT;
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt as _};
use crate::infra::home::remove_tree;

/// The formatter program that lunar runs between its two lunar-style
/// passes.
pub const TOMBI: &str = "tombi";
/// The configuration files that a formatter reads from a file's ancestors.
const CONFIGS: &[&str] = &[".lunar-style.toml", "tombi.toml", ".tombi.toml"];
/// The most files on one tombi command line.
const CHUNK: usize = 200;

/// What a format or check found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Every file formatted or checked, after the exclusions.
    pub files: Vec<PathBuf>,
    /// The files that changed (format) or would change (check).
    pub changed: Vec<PathBuf>,
}

/// The TOML files of the project at `root` that git tracks or would track
/// (untracked files that no ignore rule excludes), as absolute paths. A
/// symbolic link is left out: git records the link, not a TOML file. The
/// project must have a `tombi.toml`, without which tombi would read the
/// files as TOML 1.0 with its own defaults.
pub fn project_files(root: &Path) -> Result<Vec<PathBuf>> {
    let config = root.join("tombi.toml");
    if !config.is_file() {
        return Err(ConfigError::new(format!(
            "{} does not exist; lunar fmt formats a project with its own tombi.toml",
            config.display()
        ))
        .with_hint("add a tombi.toml at the project root (its toml-version and [format] rules); the configuration repository's is an example")
        .into());
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "*.toml",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();
    let output = match output {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing("git"));
        }
        Err(err) => return Err(err).context("cannot run git"),
    };
    if !output.status.success() {
        bail!(
            "git ls-files in {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut files: Vec<PathBuf> = output
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| root.join(OsStr::from_bytes(name)))
        // A tracked file deleted in the working tree is not formatted, and
        // neither is a link.
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file()))
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// The `tool.missing` error of `tool`, which exits 127 as `scripts/fmt.sh`
/// does, with the `missing tool: <name>` marker that `lunar check --all`
/// and the vendor's format check read.
fn missing(tool: &str) -> anyhow::Error {
    anyhow!("missing tool: {tool} (lunar fmt runs it; see `lunar doctor`)").coded(
        ErrorDetails::new("tool.missing")
            .hint(crate::infra::devtools::install_hint(tool))
            .next("lunar doctor")
            .exit_code(MISSING_TOOL_EXIT as u8),
    )
}

/// The absolute path of `tombi` in PATH; a relative entry of PATH is not
/// searched, since tombi runs in another directory.
fn tombi() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(TOMBI))
        .find(|candidate| crate::infra::runner::is_executable_file(candidate))
        .ok_or_else(|| missing(TOMBI))
}

/// Formats (`check` false) or checks `paths` (files or directories),
/// running tombi in `cwd`. An empty `paths` is no file, not the current
/// directory.
pub fn run(paths: &[PathBuf], cwd: &Path, check: bool) -> Result<Outcome> {
    if paths.is_empty() {
        return Ok(Outcome::default());
    }
    let inputs = lunar_style::files::discover_with_options(paths).map_err(|err| err.error)?;
    if inputs.is_empty() {
        return Ok(Outcome::default());
    }
    let tombi = tombi()?;
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("cannot access {}", cwd.display()))?;
    let originals = inputs
        .iter()
        .map(|input| {
            fs::read_to_string(&input.path)
                .with_context(|| format!("cannot read {}", input.path.display()))
        })
        .collect::<Result<Vec<String>>>()?;
    let fix = |text: &str, input: &lunar_style::files::Input| {
        lunar_style::fix_with_options(text, &input.options)
            .with_context(|| format!("{}: lunar-style", input.path.display()))
    };
    let files: Vec<PathBuf> = inputs.iter().map(|input| input.path.clone()).collect();
    let mut changed = Vec::new();
    if check {
        let scratch = Scratch::new()?;
        let tree = scratch.0.join("tree");
        let mirror = |path: &Path| mirror_path(&tree, path);
        for dir in std::iter::once(cwd.as_path()).chain(files.iter().filter_map(|f| f.parent())) {
            for ancestor in dir.ancestors() {
                prepare_dir(ancestor, &mirror(ancestor))?;
            }
        }
        for (input, original) in inputs.iter().zip(&originals) {
            let first = fix(original, input)?;
            let copy = mirror(&input.path);
            fs::write(&copy, first).with_context(|| format!("cannot write {}", copy.display()))?;
        }
        let copies: Vec<PathBuf> = files.iter().map(|f| mirror(f)).collect();
        format_with_tombi(&tombi, &copies, &mirror(&cwd))?;
        for (input, original) in inputs.iter().zip(&originals) {
            let copy = mirror(&input.path);
            let formatted = fs::read_to_string(&copy)
                .with_context(|| format!("cannot read {}", copy.display()))?;
            if fix(&formatted, input)? != *original {
                changed.push(input.path.clone());
            }
        }
    } else {
        for (input, original) in inputs.iter().zip(&originals) {
            let first = fix(original, input)?;
            if first != *original {
                write(&input.path, &first)?;
            }
        }
        format_with_tombi(&tombi, &files, &cwd)?;
        for (input, original) in inputs.iter().zip(&originals) {
            let formatted = fs::read_to_string(&input.path)
                .with_context(|| format!("cannot read {}", input.path.display()))?;
            let last = fix(&formatted, input)?;
            if last != formatted {
                write(&input.path, &last)?;
            }
            if last != *original {
                changed.push(input.path.clone());
            }
        }
    }
    Ok(Outcome { files, changed })
}

/// Replaces the contents of `path` in place, keeping its mode.
fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

/// Runs `tombi format --offline` on `paths` in `cwd`, a chunk at a time.
fn format_with_tombi(tombi: &Path, paths: &[PathBuf], cwd: &Path) -> Result<()> {
    for chunk in paths.chunks(CHUNK) {
        let output = Command::new(tombi)
            .args(["format", "--offline"])
            .args(chunk)
            .current_dir(cwd)
            .output()
            .with_context(|| format!("cannot run {}", tombi.display()))?;
        if !output.status.success() {
            bail!(
                "tombi format exited with {}: {}{}",
                output
                    .status
                    .code()
                    .map_or("a signal".to_string(), |c| c.to_string()),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr).trim_end()
            );
        }
    }
    Ok(())
}

/// Where `path` (absolute) is in the mirror tree `tree`.
fn mirror_path(tree: &Path, path: &Path) -> PathBuf {
    let mut out = tree.to_path_buf();
    for component in path.components() {
        if let Component::Normal(name) = component {
            out.push(name);
        }
    }
    out
}

/// Creates the mirror `copy` of the directory `dir`, with a `.git`
/// directory where `dir` is a repository root and copies of the
/// formatters' configuration files that `dir` holds.
fn prepare_dir(dir: &Path, copy: &Path) -> Result<()> {
    fs::create_dir_all(copy).with_context(|| format!("cannot create {}", copy.display()))?;
    if dir.join(".git").exists() {
        let marker = copy.join(".git");
        fs::create_dir_all(&marker)
            .with_context(|| format!("cannot create {}", marker.display()))?;
    }
    for name in CONFIGS {
        let config = dir.join(name);
        if config.is_file() {
            let target = copy.join(name);
            if !target.exists() {
                fs::copy(&config, &target).with_context(|| {
                    format!("cannot copy {} to {}", config.display(), target.display())
                })?;
            }
        }
    }
    Ok(())
}

/// A new directory below the system's temporary directory (0700: it holds
/// copies of the files checked), removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("lunar-fmt-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_paths_keep_the_absolute_layout() {
        assert_eq!(
            mirror_path(Path::new("/tmp/x/tree"), Path::new("/home/a/b.toml")),
            PathBuf::from("/tmp/x/tree/home/a/b.toml")
        );
    }

    #[test]
    fn no_paths_is_no_file() {
        let outcome = run(&[], Path::new("/"), true).expect("nothing to do");
        assert_eq!(outcome, Outcome::default());
    }
}
