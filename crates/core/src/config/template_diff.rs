// SPDX-License-Identifier: Apache-2.0
//! `lunar sources diff`: compare a project's `sources/<id>.toml` and
//! `toolchains.toml` with lunar's templates ([`project_template`]) key by
//! key, and with `--apply` take the template's values into the project
//! files. It is a comparison of two documents, the project's and the
//! template's: no record of an earlier template is kept, and the change shows
//! in the project's git diff.
//!
//! It reads the project's files as TOML documents and does not load the
//! project, so it also works when a newer lunar rejects them.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use serde::Serialize;

use super::staging::Temp;
use super::{SOURCES_DIR, TOOLCHAINS_FILE, is_absent, link_refused, source_file};
use crate::infra::error::ConfigError;
use crate::infra::report::EXIT_FAILURE;
use crate::tool::project_template;

/// How a key of a project file differs from the template.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// The template has another value (or another type). `--apply` takes
    /// the template's.
    Changed {
        project: toml::Value,
        template: toml::Value,
    },
    /// The template has the key and the project does not. `--apply` adds it.
    Added { template: toml::Value },
    /// An array of the project lacks items of the template's array; `extra`
    /// counts the items only the project has. `--apply` appends `missing`
    /// and keeps the project's items.
    MissingItems {
        missing: Vec<toml::Value>,
        extra: usize,
    },
    /// The project's array has every item of the template's and `extra`
    /// more. Kept.
    MoreItems { extra: usize },
    /// Only the project has the key. Kept.
    ProjectOnly,
    /// The project has a table where the template has a value of another
    /// type. Kept: the table may hold keys of the project's own.
    ProjectTable,
}

impl Change {
    /// Whether `--apply` changes the project for it.
    pub fn applies(&self) -> bool {
        matches!(
            self,
            Change::Changed { .. } | Change::Added { .. } | Change::MissingItems { .. }
        )
    }
}

/// One key of a project file that differs from the template.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyDiff {
    /// The dotted key as TOML writes it (`toolchain.clang`,
    /// `build.make_vars.LLVM`), the form `--key` takes.
    pub key: String,
    #[serde(skip)]
    pub path: Vec<String>,
    #[serde(flatten)]
    pub change: Change,
}

/// The state of one project file against its template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    /// Every key equals the template.
    Same,
    /// Some key differs; see `keys`.
    Differs,
    /// lunar has no template of this source (the project's own source).
    NoTemplate,
    /// The project has no such file; `lunar init` writes it.
    Missing,
}

/// One project file compared with its template.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileDiff {
    /// The file, relative to the project root.
    pub file: String,
    /// The template it is compared with: the source id, or
    /// `toolchains.toml`; `None` when lunar has none.
    pub template: Option<String>,
    pub status: FileStatus,
    pub keys: Vec<KeyDiff>,
    /// The text compared, which [`apply`] requires the file still to have.
    #[serde(skip)]
    text: Option<String>,
}

/// Compares the project files at `root` with lunar's templates: the sources
/// named by `ids`, or `toolchains.toml` and every `sources/*.toml` of the
/// project when `ids` is empty. An id that is neither a template nor a
/// project source is `source.unknown`.
pub fn diff(root: &Path, ids: &[String]) -> Result<Vec<FileDiff>> {
    let mut files = Vec::new();
    if ids.is_empty() {
        files.push(compare(
            root,
            TOOLCHAINS_FILE,
            Some((TOOLCHAINS_FILE, project_template::TOOLCHAINS)),
        )?);
        for id in project_source_ids(root)? {
            let template = project_template::source(&id).map(|text| (id.as_str(), text));
            files.push(compare(root, &source_file(&id), template)?);
        }
    } else {
        for id in ids {
            let template = project_template::source(id).map(|text| (id.as_str(), text));
            let file = source_file(id);
            if template.is_none() && !root.join(&file).is_file() {
                return Err(ConfigError::new(format!(
                    "unknown source {id:?}: the project has no {file} and lunar has no template of it"
                ))
                .with_code("source.unknown")
                .with_hint(format!(
                    "name a source of the project or one of lunar's templates ({})",
                    project_template::source_ids()
                ))
                .with_next("lunar sources list")
                .into());
            }
            if !files.iter().any(|f: &FileDiff| f.file == file) {
                files.push(compare(root, &file, template)?);
            }
        }
    }
    Ok(files)
}

/// The ids of the project's `sources/*.toml`, sorted.
fn project_source_ids(root: &Path) -> Result<Vec<String>> {
    let dir = root.join(SOURCES_DIR);
    let mut ids = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", dir.display())),
    };
    for entry in entries {
        let path = entry
            .with_context(|| format!("cannot read {}", dir.display()))?
            .path();
        if path.extension().is_some_and(|ext| ext == "toml")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            ids.push(stem.to_string());
        }
    }
    ids.sort();
    Ok(ids)
}

fn compare(root: &Path, file: &str, template: Option<(&str, &str)>) -> Result<FileDiff> {
    let path = root.join(file);
    let Some((name, template_text)) = template else {
        return Ok(FileDiff {
            file: file.to_string(),
            template: None,
            status: FileStatus::NoTemplate,
            keys: Vec::new(),
            text: None,
        });
    };
    if is_absent(&path) {
        return Ok(FileDiff {
            file: file.to_string(),
            template: Some(name.to_string()),
            status: FileStatus::Missing,
            keys: Vec::new(),
            text: None,
        });
    }
    let text = fs::read_to_string(&path).with_context(|| format!("cannot read {file}"))?;
    let project = parse_table(&text, file)?;
    let template: toml::Table = template_text
        .parse()
        .with_context(|| format!("lunar's template of {file} is not valid TOML"))?;
    let keys = diff_tables(&project, &template, &mut Vec::new());
    Ok(FileDiff {
        file: file.to_string(),
        template: Some(name.to_string()),
        status: if keys.is_empty() {
            FileStatus::Same
        } else {
            FileStatus::Differs
        },
        keys,
        text: Some(text),
    })
}

fn parse_table(text: &str, file: &str) -> Result<toml::Table> {
    text.parse::<toml::Table>().map_err(|err| {
        ConfigError::new(format!("{file}: {}", err.message()))
            .with_code("config.invalid")
            .with_at(file)
            .with_hint("fix the TOML syntax of the file and retry")
            .with_next("lunar check --offline")
            .into()
    })
}

/// The keys in which `project` differs from `template`, under `prefix`.
/// Tables are compared key by key; arrays by their items, ignoring order.
pub fn diff_tables(
    project: &toml::Table,
    template: &toml::Table,
    prefix: &mut Vec<String>,
) -> Vec<KeyDiff> {
    let mut out = Vec::new();
    for (key, template_value) in template {
        prefix.push(key.clone());
        match project.get(key) {
            None => out.push(key_diff(
                prefix,
                Change::Added {
                    template: template_value.clone(),
                },
            )),
            Some(toml::Value::Table(own)) if template_value.is_table() => {
                let template_table = template_value.as_table().expect("checked above");
                out.extend(diff_tables(own, template_table, prefix));
            }
            Some(toml::Value::Array(own)) if template_value.is_array() => {
                let template_items = template_value.as_array().expect("checked above");
                let missing: Vec<toml::Value> = template_items
                    .iter()
                    .filter(|item| !own.contains(item))
                    .cloned()
                    .collect();
                let extra = own
                    .iter()
                    .filter(|item| !template_items.contains(item))
                    .count();
                if !missing.is_empty() {
                    out.push(key_diff(prefix, Change::MissingItems { missing, extra }));
                } else if extra > 0 {
                    out.push(key_diff(prefix, Change::MoreItems { extra }));
                }
            }
            Some(toml::Value::Table(_)) => out.push(key_diff(prefix, Change::ProjectTable)),
            Some(own) if own != template_value => out.push(key_diff(
                prefix,
                Change::Changed {
                    project: own.clone(),
                    template: template_value.clone(),
                },
            )),
            Some(_) => {}
        }
        prefix.pop();
    }
    for key in project.keys().filter(|key| !template.contains_key(*key)) {
        prefix.push(key.clone());
        out.push(key_diff(prefix, Change::ProjectOnly));
        prefix.pop();
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn key_diff(path: &[String], change: Change) -> KeyDiff {
    KeyDiff {
        key: key_text(path),
        path: path.to_vec(),
        change,
    }
}

/// `path` as a dotted TOML key on one line, quoting the parts that are not
/// bare keys.
pub fn key_text(path: &[String]) -> String {
    lunar_style::key_text(path)
}

/// `values` as TOML, comma-separated, for messages.
pub fn values_text(values: &[toml::Value]) -> String {
    values
        .iter()
        .map(toml::Value::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The keys `--apply` changed in one project file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Applied {
    /// The file, relative to the project root.
    pub file: String,
    pub keys: Vec<KeyDiff>,
}

/// Takes the template's values of the chosen keys (the ones that
/// [`Change::applies`]) into each project file of `chosen`, keeping its other
/// values, its comments and its layout, and returns the files changed.
///
/// Every file is rewritten in memory first, and nothing is written unless
/// each rewrite holds exactly the expected values and each file still has the
/// text [`diff`] compared. Each rewrite is then written to a new file next to
/// the project file; once all are written, every project file is checked
/// again, and then each new file gets its project file's permissions and is
/// renamed over it. A file that is a symbolic link, or that is in a
/// `sources/` that is one, is refused (`config.link`).
///
/// The checks are made by path: they catch a file changed while the command
/// runs up to the last check, not a change made between that check and the
/// rename, nor a directory moved meanwhile.
pub fn apply(root: &Path, chosen: &[(&FileDiff, Vec<&KeyDiff>)]) -> Result<Vec<Applied>> {
    let mut rewrites = Vec::new();
    for (file, keys) in chosen {
        if let Some(rewrite) = prepare(root, file, keys)? {
            rewrites.push(rewrite);
        }
    }
    let mut staged = Vec::new();
    for rewrite in rewrites {
        let temp = Temp::write(&rewrite.path, &rewrite.text, 0o600)?;
        staged.push((rewrite, temp));
    }
    for (rewrite, _) in &staged {
        rewrite.unchanged()?;
    }
    let mut applied: Vec<Applied> = Vec::new();
    for (rewrite, temp) in staged {
        match rewrite.commit(temp) {
            Ok(done) => applied.push(done),
            Err(err) if applied.is_empty() => return Err(err),
            Err(err) => {
                let done: Vec<&str> = applied.iter().map(|a| a.file.as_str()).collect();
                return Err(err.context(format!("{} already replaced", done.join(", "))));
            }
        }
    }
    Ok(applied)
}

/// A project file rewritten in memory.
struct Rewrite {
    root: PathBuf,
    file: String,
    path: PathBuf,
    /// The text read, which the file must still have when it is replaced.
    read: String,
    text: String,
    keys: Vec<KeyDiff>,
}

/// The rewrite of `file` for the `keys` of it that apply, or `None` when no
/// key applies.
fn prepare(root: &Path, file: &FileDiff, keys: &[&KeyDiff]) -> Result<Option<Rewrite>> {
    let keys: Vec<&KeyDiff> = keys
        .iter()
        .copied()
        .filter(|k| k.change.applies())
        .collect();
    if keys.is_empty() {
        return Ok(None);
    }
    let name = file.file.as_str();
    let path = root.join(name);
    regular_file(root, name)?;
    let read = fs::read_to_string(&path).with_context(|| format!("cannot read {name}"))?;
    if file.text.as_deref() != Some(read.as_str()) {
        return Err(changed(name).into());
    }
    let mut expected = parse_table(&read, name)?;
    let mut edits = Vec::new();
    for key in &keys {
        match &key.change {
            Change::Changed { template, .. } | Change::Added { template } => {
                set(&mut expected, &key.path, template.clone())?;
                edits.push(lunar_style::Edit::Set {
                    path: key.path.clone(),
                    value: template.to_string(),
                });
            }
            Change::MissingItems { missing, .. } => {
                let Some(toml::Value::Array(items)) = get_mut(&mut expected, &key.path) else {
                    bail!("{name}: {} is not an array", key.key);
                };
                items.extend(missing.iter().cloned());
                edits.push(lunar_style::Edit::Append {
                    path: key.path.clone(),
                    items: missing.iter().map(toml::Value::to_string).collect(),
                });
            }
            Change::MoreItems { .. } | Change::ProjectOnly | Change::ProjectTable => {}
        }
    }
    let options = style_options(&path);
    let text = lunar_style::edit(&read, &edits, &options)
        .with_context(|| format!("cannot rewrite {name}; edit it by hand"))?;
    let written: toml::Table = text
        .parse()
        .with_context(|| format!("the rewrite of {name} is not valid TOML; nothing was written"))?;
    ensure!(
        same_table(&written, &expected),
        "the rewrite of {name} does not hold the expected values; nothing was written"
    );
    Ok(Some(Rewrite {
        root: root.to_path_buf(),
        file: name.to_string(),
        path,
        read,
        text,
        keys: keys.into_iter().cloned().collect(),
    }))
}

impl Rewrite {
    /// The metadata of the project file, which must still be a regular file
    /// with the text read.
    fn unchanged(&self) -> Result<fs::Metadata> {
        let metadata = regular_file(&self.root, &self.file)?;
        let now =
            fs::read_to_string(&self.path).with_context(|| format!("cannot read {}", self.file))?;
        if now != self.read {
            return Err(changed(&self.file).into());
        }
        Ok(metadata)
    }

    /// Renames `temp`, the rewrite written next to the project file, over it,
    /// with the permissions the project file has now.
    fn commit(self, temp: Temp) -> Result<Applied> {
        let metadata = self.unchanged()?;
        temp.replace(&self.path, metadata.permissions())?;
        Ok(Applied {
            file: self.file,
            keys: self.keys,
        })
    }
}

/// The metadata of the project file `file` (relative to `root`), which must
/// be a regular file reached without a symbolic link below `root`.
fn regular_file(root: &Path, file: &str) -> Result<fs::Metadata> {
    let mut at = PathBuf::new();
    let mut metadata = None;
    for part in Path::new(file).components() {
        at.push(part);
        let found = fs::symlink_metadata(root.join(&at))
            .with_context(|| format!("cannot read {}", at.display()))?;
        if found.file_type().is_symlink() {
            return Err(link_refused(&at.to_string_lossy(), "lunar sources diff --apply").into());
        }
        metadata = Some(found);
    }
    let metadata = metadata.context("empty project file name")?;
    ensure!(metadata.is_file(), "{file} is not a regular file");
    Ok(metadata)
}

/// `sources.changed`: `file` no longer has the text compared.
fn changed(file: &str) -> ConfigError {
    ConfigError::new(format!(
        "{file} changed after it was compared with its template; it was not rewritten"
    ))
    .with_code("sources.changed")
    .with_at(file)
    .with_hint("run the command again to compare the file as it is now")
    .with_next("lunar sources diff")
    .with_exit_code(EXIT_FAILURE)
}

/// Whether two tables hold the same values, a NaN being the same as a NaN.
fn same_table(a: &toml::Table, b: &toml::Table) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(key, value)| b.get(key).is_some_and(|other| same_value(value, other)))
}

fn same_value(a: &toml::Value, b: &toml::Value) -> bool {
    match (a, b) {
        (toml::Value::Float(x), toml::Value::Float(y)) => x == y || x.is_nan() && y.is_nan(),
        (toml::Value::Array(x), toml::Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_value(x, y))
        }
        (toml::Value::Table(x), toml::Value::Table(y)) => same_table(x, y),
        _ => a == b,
    }
}

/// The style policy of the repository that holds `path` (its
/// `.lunar-style.toml`), or the default one.
pub(crate) fn style_options(path: &Path) -> lunar_style::Options {
    lunar_style::files::discover_with_options(&[path.to_path_buf()])
        .ok()
        .and_then(|inputs| inputs.into_iter().next())
        .map_or_else(lunar_style::Options::default, |input| input.options)
}

fn get_mut<'a>(table: &'a mut toml::Table, path: &[String]) -> Option<&'a mut toml::Value> {
    let (last, parents) = path.split_last()?;
    let mut table = table;
    for part in parents {
        table = table.get_mut(part)?.as_table_mut()?;
    }
    table.get_mut(last)
}

fn set(table: &mut toml::Table, path: &[String], value: toml::Value) -> Result<()> {
    let (last, parents) = path.split_last().context("empty key")?;
    let mut table = table;
    for part in parents {
        table = table
            .entry(part.clone())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .with_context(|| format!("{part} is not a table"))?;
    }
    table.insert(last.clone(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    fn keys(project: &str, template: &str) -> Vec<(String, Change)> {
        diff_tables(&table(project), &table(template), &mut Vec::new())
            .into_iter()
            .map(|k| (k.key, k.change))
            .collect()
    }

    #[test]
    fn keys_are_compared_one_by_one() {
        let template =
            "a = 1\n[t]\nclang = \"r2\"\nlists = [\"x\", \"y\"]\nnew = true\n[t.vars]\nA = \"1\"\n";
        let project = "a = 1\nmine = 2\n[t]\nclang = \"r1\"\nlists = [\"y\", \"x\", \"z\"]\n[t.vars]\nA = \"1\"\nB = \"2\"\n";
        assert_eq!(
            keys(project, template),
            [
                ("mine".to_string(), Change::ProjectOnly),
                (
                    "t.clang".to_string(),
                    Change::Changed {
                        project: "r1".into(),
                        template: "r2".into()
                    }
                ),
                ("t.lists".to_string(), Change::MoreItems { extra: 1 }),
                (
                    "t.new".to_string(),
                    Change::Added {
                        template: true.into()
                    }
                ),
                ("t.vars.B".to_string(), Change::ProjectOnly),
            ]
        );
        assert_eq!(keys(template, template), []);
        // Items the project lacks, with its own kept.
        assert_eq!(
            keys("l = [\"z\"]\n", "l = [\"x\", \"z\"]\n"),
            [(
                "l".to_string(),
                Change::MissingItems {
                    missing: vec!["x".into()],
                    extra: 0
                }
            )]
        );
        // A table where the template has another value is the project's,
        // at the root and inside a table; the reverse is a change.
        assert_eq!(
            keys(
                "v = { a = 1 }\n[t]\nw = { b = 2 }\n",
                "v = 1\n[t]\nw = [1]\n"
            ),
            [
                ("t.w".to_string(), Change::ProjectTable),
                ("v".to_string(), Change::ProjectTable)
            ]
        );
        assert_eq!(
            keys("v = 1\n", "v = { a = 1 }\n"),
            [(
                "v".to_string(),
                Change::Changed {
                    project: 1.into(),
                    template: toml::Value::Table(table("a = 1"))
                }
            )]
        );
    }

    #[test]
    fn keys_are_written_as_toml_keys() {
        let path = ["build", "make_vars", "A.B", ""].map(String::from);
        assert_eq!(key_text(&path), "build.make_vars.\"A.B\".\"\"");
        let path = ["own\nkey"].map(String::from);
        assert_eq!(key_text(&path), "\"own\\nkey\"");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lunar-sources-diff-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sources")).unwrap();
        dir
    }

    #[test]
    fn a_project_written_by_init_is_the_same_as_the_templates() {
        let root = scratch("init");
        crate::config::init::init(&root, &[]).unwrap();
        fs::write(root.join("sources/vendor-x.toml"), "id = \"vendor-x\"\n").unwrap();
        let files = diff(&root, &[]).unwrap();
        let statuses: Vec<(&str, FileStatus)> =
            files.iter().map(|f| (f.file.as_str(), f.status)).collect();
        assert_eq!(statuses.len(), 8);
        assert_eq!(statuses[0], ("toolchains.toml", FileStatus::Same));
        assert!(
            statuses.contains(&("sources/vendor-x.toml", FileStatus::NoTemplate)),
            "{statuses:?}"
        );
        assert_eq!(
            statuses
                .iter()
                .filter(|(_, status)| *status == FileStatus::Same)
                .count(),
            7
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn named_sources_are_compared_and_an_unknown_one_is_an_error() {
        let root = scratch("named");
        let files = diff(&root, &["android16-6.12".to_string()]).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status, FileStatus::Missing);
        let err = diff(&root, &["vendor-x".to_string()]).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "source.unknown"
        );
        // Something that is not a file at the path is not missing.
        fs::create_dir(root.join("sources/android16-6.12.toml")).unwrap();
        assert!(diff(&root, &["android16-6.12".to_string()]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_takes_the_chosen_keys_and_keeps_the_rest() {
        let root = scratch("apply");
        crate::config::init::init(&root, &["android15-6.6".to_string()]).unwrap();
        let file = "sources/android15-6.6.toml";
        let path = root.join(file);
        let template = fs::read_to_string(&path).unwrap();
        // The project pins another clang on purpose, adds vendor lists,
        // drops a make variable and has a key of its own.
        let own = template
            .replace("clang = \"r510928\"", "# Pinned for the vendor.\nclang = \"r487747c\"")
            .replace(
                "symbol_lists = [\"android/abi_gki_aarch64\"]",
                "symbol_lists = [\n  \"android/abi_gki_aarch64\",\n  \"android/abi_gki_aarch64_qcom\",\n]",
            )
            .replace("  LLVM_IAS = \"1\",\n", "")
            .replace("gendwarfksyms = false\n", "gendwarfksyms = false\nmine = 1\n");
        assert_ne!(own, template);
        fs::write(&path, &own).unwrap();
        let files = diff(&root, &["android15-6.6".to_string()]).unwrap();
        let found: Vec<&str> = files[0].keys.iter().map(|k| k.key.as_str()).collect();
        assert_eq!(
            found,
            [
                "build.make_vars.LLVM_IAS",
                "expect.mine",
                "kmi.symbol_lists",
                "toolchain.clang"
            ]
        );

        // Only the named key.
        let chosen: Vec<&KeyDiff> = files[0]
            .keys
            .iter()
            .filter(|k| k.key == "toolchain.clang")
            .collect();
        let changed = apply(&root, &[(&files[0], chosen)]).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].keys.len(), 1);
        let after = fs::read_to_string(&path).unwrap();
        assert_eq!(after, own.replace("r487747c", "r510928"));
        assert!(after.contains("# Pinned for the vendor.\nclang = \"r510928\""));

        // Everything that applies: the variable comes back, the project's
        // list items and its own key stay.
        let files = diff(&root, &["android15-6.6".to_string()]).unwrap();
        let all: Vec<&KeyDiff> = files[0].keys.iter().collect();
        let changed = apply(&root, &[(&files[0], all)]).unwrap();
        assert_eq!(changed[0].keys.len(), 1, "{changed:?}");
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("LLVM_IAS = \"1\""), "{after}");
        assert!(after.contains("android/abi_gki_aarch64_qcom"), "{after}");
        assert!(after.contains("mine = 1"), "{after}");
        assert_eq!(lunar_style::check(&after).unwrap(), Vec::new());
        let files = diff(&root, &["android15-6.6".to_string()]).unwrap();
        assert!(files[0].keys.iter().all(|k| !k.change.applies()));
        let _ = fs::remove_dir_all(&root);
    }

    /// Every key of every file that `--apply` takes.
    fn everything(files: &[FileDiff]) -> Vec<(&FileDiff, Vec<&KeyDiff>)> {
        files.iter().map(|f| (f, f.keys.iter().collect())).collect()
    }

    fn code(err: &anyhow::Error) -> &'static str {
        crate::infra::error::error_report(err).code
    }

    /// A project of one source whose clang differs from the template.
    fn outdated(name: &str) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let root = scratch(name);
        crate::config::init::init(&root, &["android15-6.6".to_string()]).unwrap();
        let path = root.join("sources/android15-6.6.toml");
        let own = fs::read_to_string(&path)
            .unwrap()
            .replace("clang = \"r510928\"", "clang = \"r487747c\"");
        fs::write(&path, &own).unwrap();
        (root, path, own)
    }

    #[test]
    fn apply_writes_a_new_file_with_the_permissions_and_renames_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let (root, path, _) = outdated("staging");
        // A file at the name an earlier lunar staged to is someone else's.
        let draft = root.join("sources/android15-6.6.toml.new");
        fs::write(&draft, "draft\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let files = diff(&root, &[]).unwrap();
        apply(&root, &everything(&files)).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("r510928"));
        assert_eq!(fs::read_to_string(&draft).unwrap(), "draft\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let mut left: Vec<String> = fs::read_dir(root.join("sources"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["android15-6.6.toml", "android15-6.6.toml.new"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_does_not_write_through_links() {
        // The file is a link.
        let (root, path, own) = outdated("link-file");
        let elsewhere = root.join("elsewhere.toml");
        fs::rename(&path, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let files = diff(&root, &[]).unwrap();
        let err = apply(&root, &everything(&files)).unwrap_err();
        assert_eq!(code(&err), "config.link", "{err:#}");
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), own);
        let _ = fs::remove_dir_all(&root);

        // sources/ is a link.
        let (root, _, own) = outdated("link-dir");
        let moved = root.join("moved-sources");
        fs::rename(root.join("sources"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, root.join("sources")).unwrap();
        let files = diff(&root, &[]).unwrap();
        let err = apply(&root, &everything(&files)).unwrap_err();
        assert_eq!(code(&err), "config.link", "{err:#}");
        assert_eq!(
            fs::read_to_string(moved.join("android15-6.6.toml")).unwrap(),
            own
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_changed_after_the_comparison_is_not_rewritten() {
        let (root, path, own) = outdated("changed");
        let files = diff(&root, &[]).unwrap();
        let edited = own.replace("clang = \"r487747c\"", "clang = \"r999999\"");
        fs::write(&path, &edited).unwrap();
        let err = apply(&root, &everything(&files)).unwrap_err();
        assert_eq!(code(&err), "sources.changed", "{err:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_file_is_checked_again_before_it_is_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let (root, path, own) = outdated("recheck");
        let files = diff(&root, &[]).unwrap();
        let chosen: Vec<&KeyDiff> = files[1].keys.iter().collect();
        let staged = |root: &Path| {
            let rewrite = prepare(root, &files[1], &chosen).unwrap().unwrap();
            let temp = Temp::write(&rewrite.path, &rewrite.text, 0o600).unwrap();
            let temp_path = temp.path().to_path_buf();
            (rewrite, temp, temp_path)
        };
        // Changed after it was written next to it: not replaced, and the new
        // file is gone.
        let (rewrite, temp, temp_path) = staged(&root);
        let edited = own.replace("r487747c", "r999999");
        fs::write(&path, &edited).unwrap();
        let err = rewrite.commit(temp).unwrap_err();
        assert_eq!(code(&err), "sources.changed", "{err:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(!temp_path.exists());
        // Its permissions are taken when it is replaced.
        fs::write(&path, &own).unwrap();
        let (rewrite, temp, _) = staged(&root);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        rewrite.commit(temp).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("r510928"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_file_is_written_when_one_cannot_be_rewritten() {
        let (root, _, _) = outdated("all-or-none");
        // toolchains.toml takes a change; the source's prebuilts_ref is an
        // array with a comment inside, which the template's string would
        // replace and drop.
        let toolchains = root.join("toolchains.toml");
        let own_toolchains = fs::read_to_string(&toolchains).unwrap().replace(
            "platform/prebuilts/clang-tools",
            "platform/prebuilts/clang-tools-own",
        );
        fs::write(&toolchains, &own_toolchains).unwrap();
        let source = root.join("sources/android15-6.6.toml");
        let own_source = fs::read_to_string(&source).unwrap().replace(
            "prebuilts_ref = \"main-kernel-build-2024\"",
            "prebuilts_ref = [\n  # Ours.\n  \"a\",\n  \"b\",\n]",
        );
        fs::write(&source, &own_source).unwrap();
        let files = diff(&root, &[]).unwrap();
        let chosen: Vec<(&FileDiff, Vec<&KeyDiff>)> = files
            .iter()
            .map(|f| {
                let keys = f
                    .keys
                    .iter()
                    .filter(|k| k.key != "toolchain.clang")
                    .collect();
                (f, keys)
            })
            .collect();
        let err = apply(&root, &chosen).unwrap_err();
        assert!(format!("{err:#}").contains("cannot rewrite"), "{err:#}");
        assert_eq!(fs::read_to_string(&toolchains).unwrap(), own_toolchains);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_nan_elsewhere_in_the_file_does_not_stop_a_rewrite() {
        let (root, path, own) = outdated("nan");
        fs::write(
            &path,
            own.replace("[toolchain]\n", "[toolchain]\nmy_note = nan\n"),
        )
        .unwrap();
        let files = diff(&root, &[]).unwrap();
        let chosen: Vec<(&FileDiff, Vec<&KeyDiff>)> = files
            .iter()
            .map(|f| {
                (
                    f,
                    f.keys
                        .iter()
                        .filter(|k| k.key == "toolchain.clang")
                        .collect(),
                )
            })
            .collect();
        let changed = apply(&root, &chosen).unwrap();
        assert_eq!(changed.len(), 1);
        let after = fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("r510928") && after.contains("my_note = nan"),
            "{after}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
