// SPDX-License-Identifier: Apache-2.0
//! `lunar vendor bless`: rewrites the goldens that the sources of the vendor features
//! determine, so that a person reviews their diff instead of writing them: the `unsafe`
//! budget entries in each owning vendor's `allow/`, each feature's CRC pin golden
//! `abi/crc-pins.txt` ([`crate::kmi::crc_pins`]) and its ABI surface golden
//! `abi/surface.txt` ([`crate::kmi::abi_surface`]).
//!
//! Every selected feature is scanned before anything is written; a scan that cannot count
//! every source, a new budget that needs a reason only a person can give, or an entry file
//! that does not parse writes nothing. Only files whose text changes are written. The
//! target must be a git working tree, where the diff is reviewed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::allow::{self, Entry, Expiry, FFI_PERMANENT_REASON, FFI_REASON, Kind, UNSAFE};
use crate::build::index::IndexedFeature;
use crate::build::index::VendorIndex;
use crate::build::manifest::objects::ffi_dir_of;
use crate::infra::error::ConfigError;
use crate::kmi::abi_surface;
use crate::kmi::crc_pins::{self, Pin};
use crate::kmi::scan::Scanned;
use crate::source::version::Date;

/// The JSON format version of `lunar vendor bless`.
pub const BLESS_SCHEMA_VERSION: u32 = 1;
/// The code of every refusal of `lunar vendor bless`.
pub const BLESS_FAILED: &str = "vendor.bless_failed";
/// The entry file that takes the budget entries of features that have none.
const UNSAFE_FILE: &str = "unsafe.toml";

/// What `lunar vendor bless` did.
#[derive(Debug, Clone, Serialize)]
pub struct Blessed {
    pub schema_version: u32,
    /// The working tree that was written.
    pub root: String,
    /// The features that were scanned, in ID order.
    pub features: Vec<String>,
    /// The files that changed, in path order.
    pub changed: Vec<ChangedFile>,
}

/// One file that `lunar vendor bless` wrote or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedFile {
    /// Relative to the vendor root.
    pub file: String,
    /// `unsafe` (an entry file of `allow/`), `crc-pins` (`abi/crc-pins.txt`) or
    /// `abi-surface` (`abi/surface.txt`).
    pub kind: &'static str,
    /// `written` or `removed`.
    pub action: &'static str,
}

/// Rewrites the goldens of the features `ids` of the vendor working tree `root`, and gives
/// the pins of the features `renew` the review date `today` (they are blessed too). With
/// neither `ids` nor `renew`, every feature is blessed. Nothing is written when a file to
/// write lies below a symbolic link. `scan` asks the Rust runtime's plugin about the selected
/// features of the index and the runtime's provider ([`crate::kmi::scan::scan_tree`]).
pub fn bless(
    root: &Path,
    ids: &[String],
    renew: &[String],
    today: Date,
    scan: &dyn Fn(&VendorIndex, &BTreeSet<String>) -> Result<Scanned>,
) -> Result<Blessed> {
    bless_with(
        root,
        crate::config::LUNAR_VENDOR,
        &|| VendorIndex::from_dir_report(root),
        ids,
        renew,
        today,
        scan,
    )
}

/// [`bless`] of the working tree `root` of the repository `repo`, indexed
/// by `index` once it is known to be the top of a git working tree. An
/// index that composes `repo` with other repositories
/// ([`crate::build::vendor::selected_view`]) finds the Rust runtime's
/// provider and its facts wherever they are; only the features of `repo`
/// are named, blessed and written.
pub fn bless_with(
    root: &Path,
    repo: &str,
    index: &dyn Fn()
        -> Result<std::result::Result<VendorIndex, Vec<crate::build::problem::Problem>>>,
    ids: &[String],
    renew: &[String],
    today: Date,
    scan: &dyn Fn(&VendorIndex, &BTreeSet<String>) -> Result<Scanned>,
) -> Result<Blessed> {
    require_work_tree(root, "lunar vendor bless")?;
    let mut index = match index()? {
        Ok(index) => index,
        Err(_) => {
            return Err(refusal(
                vec!["the vendor tree cannot be indexed".to_string()],
                "fix what lunar vendor check reports first",
            ));
        }
    };
    // The features of `repo`: every feature of an index of one repository.
    let several = index.parts().len() > 1;
    let own = |id: &str| !several || index.repository_of(id) == repo;
    let resolve = |names: &[String]| -> Result<BTreeSet<String>> {
        let resolved = index.resolve(names)?;
        crate::build::vendor::foreign_names(&index, &resolved, repo, &own, "bless")?;
        Ok(resolved.ids().into_iter().collect())
    };
    let renew: BTreeSet<String> = if renew.is_empty() {
        BTreeSet::new()
    } else {
        resolve(renew)?
    };
    // Renewal names features to bless; only no IDs at all select the whole tree.
    let mut selected: BTreeSet<String> = if !ids.is_empty() {
        resolve(ids)?
    } else if renew.is_empty() {
        index
            .features
            .keys()
            .filter(|id| own(id))
            .cloned()
            .collect()
    } else {
        BTreeSet::new()
    };
    selected.extend(renew.iter().cloned());
    let mut problems = Vec::new();
    let mut writes: BTreeMap<String, (Option<String>, &'static str)> = BTreeMap::new();
    // What bless writes is for the selected features alone, but their
    // facts need the facade table of the Rust runtime's provider: the scan
    // reads it too.
    let mut read = selected.clone();
    if let Ok(Some(runtime)) = crate::build::rust_runtime::of(&index) {
        read.insert(runtime.feature);
    }
    let scanned = scan(&index, &read)?;
    crate::build::facts::attach_scanned(&mut index, &scanned);
    let vendors = allow::repository_vendors(&index, repo);
    for (file, text) in unsafe_files(
        root,
        &index,
        &vendors,
        &selected,
        &scanned,
        today,
        &mut problems,
    )? {
        writes.insert(file, (text, UNSAFE));
    }
    for id in &selected {
        if let Some(text) = crc_golden(root, id, renew.contains(id), today, &mut problems)? {
            writes.insert(format!("{id}/{}", crc_pins::FILE), (text, "crc-pins"));
        }
        if let Some(feature) = index.features.get(id)
            && let Some(text) = surface_golden(root, feature, &mut problems)
        {
            writes.insert(format!("{id}/{}", abi_surface::FILE), (text, "abi-surface"));
        }
    }
    if !problems.is_empty() {
        return Err(refusal(
            problems,
            "fix the sources or entries it names and run lunar vendor bless again; it wrote nothing",
        ));
    }
    // Only files whose text changes are written. A file that exists but cannot be read
    // as text is not taken for the text bless would write, nor for a missing one.
    let mut unreadable = Vec::new();
    writes.retain(|file, (text, _)| {
        let path = root.join(file);
        match fs::read(&path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(old) => Some(old) != *text,
                Err(_) => {
                    unreadable.push(format!("{file}: is not UTF-8 text"));
                    false
                }
            },
            // A dangling symbolic link is kept for the refusal below.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                text.is_some() || fs::symlink_metadata(&path).is_ok()
            }
            Err(err) => {
                unreadable.push(format!("{file}: cannot read it: {err}"));
                false
            }
        }
    });
    if !unreadable.is_empty() {
        return Err(refusal(
            unreadable,
            "repair or delete the files it names and run lunar vendor bless again; it wrote nothing",
        ));
    }
    let linked: Vec<String> = writes
        .keys()
        .filter_map(|file| linked_component(root, file, "lunar vendor bless"))
        .collect();
    if !linked.is_empty() {
        return Err(refusal(
            linked,
            "replace the symbolic links with the directories or files of the vendor working tree and run lunar vendor bless again; it wrote nothing",
        ));
    }
    let mut changed = Vec::new();
    for (file, (text, kind)) in writes {
        let path = root.join(&file);
        let action = match &text {
            Some(text) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("cannot create {}", parent.display()))?;
                }
                replace_file(&path, text)?;
                "written"
            }
            None => {
                fs::remove_file(&path)
                    .with_context(|| format!("cannot remove {}", path.display()))?;
                "removed"
            }
        };
        changed.push(ChangedFile { file, kind, action });
    }
    Ok(Blessed {
        schema_version: BLESS_SCHEMA_VERSION,
        root: root.display().to_string(),
        features: selected.into_iter().collect(),
        changed,
    })
}

/// Why `command` must not write `file`, relative to the working tree `root`: a component
/// of its path below `root` (a directory or the file itself) is a symbolic link, which
/// could lead the write out of the working tree. Components that do not exist yet are
/// created.
pub(crate) fn linked_component(root: &Path, file: &str, command: &str) -> Option<String> {
    let mut path = root.to_path_buf();
    for component in Path::new(file).components() {
        path.push(component);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if metadata.file_type().is_symlink() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            return Some(format!(
                "{file}: {} is a symbolic link; {command} writes only inside the vendor working tree",
                relative.display()
            ));
        }
    }
    None
}

/// Writes `text` to a new file next to `path` and renames it over `path`, so a `path`
/// that is a hard link of a file elsewhere (outside the working tree too) gets a new
/// inode and the other name keeps its contents. An existing `path` keeps its permissions;
/// a new one gets mode 0644 on Unix. Until then the new file has mode 0600, so the text
/// of a file that others cannot read is never readable to them. Only a file that this
/// call created is removed when it fails.
pub(crate) fn replace_file(path: &Path, text: &str) -> Result<()> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?;
    let permissions = match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("cannot read the permissions of {}", path.display()));
        }
    };
    let mut temporary = name.to_os_string();
    temporary.push(format!(".bless-{}", std::process::id()));
    let temporary = path.with_file_name(temporary);
    let mut file =
        create_temporary(&temporary).with_context(|| format!("cannot write {}", path.display()))?;
    let written = (|| -> Result<()> {
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        match permissions {
            Some(permissions) => file.set_permissions(permissions)?,
            #[cfg(unix)]
            None => {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o644))?;
            }
            #[cfg(not(unix))]
            None => {}
        }
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.with_context(|| format!("cannot write {}", path.display()))
}

/// Creates the file `path`, which must not exist yet, with mode 0600 on Unix.
fn create_temporary(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn refusal(problems: Vec<String>, hint: &str) -> anyhow::Error {
    ConfigError::many(problems)
        .with_code(BLESS_FAILED)
        .with_hint(hint)
        .with_next("lunar vendor check")
        .into()
}

/// A locked vendor commit is read-only: `command` writes the top of a git working tree
/// only, where its diff is reviewed.
pub(crate) fn require_work_tree(root: &Path, command: &str) -> Result<()> {
    let top = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|top| fs::canonicalize(top.trim_end()).ok());
    if top.is_some() && top == fs::canonicalize(root).ok() {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{} is not the top of a git working tree; {command} writes the goldens into a working tree, where the diff is reviewed",
        root.display()
    ))
    .with_code("vendor.directory_invalid")
    .with_hint("pass --vendor-dir with a git clone of the vendor repository")
    .with_next("lunar vendor show")
    .into())
}

/// The new text of every entry file of `allow/` of the vendors `vendors` that holds an
/// `unsafe` budget of a selected feature or takes a new one (`None`: remove the file). What
/// keeps a file from being written goes to `problems`.
fn unsafe_files(
    root: &Path,
    index: &VendorIndex,
    vendors: &[allow::VendorAllow],
    selected: &BTreeSet<String>,
    scanned: &Scanned,
    today: Date,
    problems: &mut Vec<String>,
) -> Result<BTreeMap<String, Option<String>>> {
    let owner_of = |id: &str| index.vendor_of(id).to_string();
    let provider = allow::ProviderScope::of_index(index);
    let (entries, entry_problems) =
        allow::vendor_entries(root, vendors, &owner_of, provider, today)?;
    // The entries of each file, unsafe budgets or not.
    let mut files: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for entry in entries {
        files.entry(entry.file.clone()).or_default().push(entry);
    }
    // The new items of each selected feature; `None` when it needs no entry.
    let mut counted: BTreeMap<&str, (BTreeMap<String, u64>, bool)> = BTreeMap::new();
    for id in selected {
        if let Some(failed) = scanned.unit_problem(id) {
            let err = failed.error();
            problems.push(format!("{id}: cannot count the unsafe sources: {err:#}"));
            continue;
        }
        let scan = match scanned.unsafe_scan(id, None) {
            Ok(scan) => scan,
            Err(failed) => {
                let err = failed.error();
                problems.push(format!("{id}: cannot count the unsafe sources: {err:#}"));
                continue;
            }
        };
        if !scan.complete {
            for p in scan.problems.iter().filter(|p| p.is_error()) {
                problems.push(format!(
                    "{id}: the unsafe count is incomplete: {} {}: {}",
                    p.code, p.file, p.message
                ));
            }
            continue;
        }
        let items: BTreeMap<String, u64> = scan
            .counts
            .iter()
            .filter(|(file, count)| {
                if scan.ffi.is_empty() {
                    **count != 0
                } else {
                    ffi_dir_of(&scan.ffi, file).is_some()
                }
            })
            .map(|(file, count)| (file.clone(), *count as u64))
            .collect();
        counted.insert(id.as_str(), (items, !scan.ffi.is_empty()));
    }
    // Features with a budget entry somewhere, and those that need a new one.
    let budgeted: BTreeSet<&str> = files
        .values()
        .flatten()
        .filter(|e| e.check == UNSAFE)
        .map(|e| e.scope.as_str())
        .collect();
    let mut new: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for (id, (items, ffi)) in &counted {
        if items.is_empty() || budgeted.contains(id) {
            continue;
        }
        if !ffi {
            problems.push(format!(
                "{id}: has unsafe code ({}) but no unsafe budget entry and no FFI boundary (an ffi/ directory that holds a mod.rs); write its entry by hand, with the reason the feature needs unsafe code, in its vendor's {}/{UNSAFE_FILE}",
                items
                    .iter()
                    .map(|(file, n)| format!("{file} = {n}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                allow::ALLOW_DIR
            ));
            continue;
        }
        let vendor = vendors
            .iter()
            .find(|v| v.id == index.vendor_of(id))
            .map_or(String::new(), |v| v.dir.clone());
        let file = if vendor.is_empty() {
            format!("{}/{UNSAFE_FILE}", allow::ALLOW_DIR)
        } else {
            format!("{vendor}/{}/{UNSAFE_FILE}", allow::ALLOW_DIR)
        };
        new.entry(file).or_default().push(Entry {
            kind: Kind::Budget,
            check: UNSAFE.to_string(),
            scope: id.to_string(),
            item: None,
            reason: FFI_REASON.to_string(),
            expires: Expiry::Never,
            permanent_reason: Some(FFI_PERMANENT_REASON.to_string()),
            reviewed: Some(today),
            value: None,
            items: items.clone(),
            pins: None,
            vendor: Some(index.vendor_of(id).to_string()),
            file: String::new(),
            line: None,
            standard_reasons: allow::StandardReasons {
                reason: true,
                permanent_reason: true,
            },
        });
    }
    let mut out = BTreeMap::new();
    let touched: BTreeSet<String> = files
        .iter()
        .filter(|(_, entries)| {
            entries
                .iter()
                .any(|e| e.check == UNSAFE && counted.contains_key(e.scope.as_str()))
        })
        .map(|(file, _)| file.clone())
        .chain(new.keys().cloned())
        .collect();
    for file in touched {
        let broken: Vec<String> = entry_problems
            .iter()
            .filter(|p| p.file == file)
            .map(|p| match p.line {
                Some(line) => format!("{} {file}:{line}: {}", p.code, p.message),
                None => format!("{} {file}: {}", p.code, p.message),
            })
            .collect();
        if !broken.is_empty() {
            problems.push(format!(
                "{file} has entries that lunar cannot read, which a rewrite would lose: {}",
                broken.join("; ")
            ));
            continue;
        }
        let mut entries = files.remove(&file).unwrap_or_default();
        if let Some(other) = entries.iter().find(|e| e.check != UNSAFE) {
            problems.push(format!(
                "{file} holds a {} entry besides the unsafe budgets; lunar vendor bless rewrites only entry files that hold unsafe budgets alone: move the other entries to another file of {}/",
                other.label(),
                allow::ALLOW_DIR
            ));
            continue;
        }
        let mut kept = Vec::new();
        for mut entry in entries.drain(..) {
            if let Some((items, ffi)) = counted.get(entry.scope.as_str()) {
                if items.is_empty() {
                    continue;
                }
                if !ffi && entry.standard_reasons.any() {
                    problems.push(format!(
                        "{}: {} leaves its reasons out, which only a feature with an FFI boundary (an ffi/ directory that holds a mod.rs) may; write them by hand",
                        entry.place(),
                        entry.label()
                    ));
                }
                entry.items = items.clone();
                // The standard sentences are the default of a feature with an FFI boundary.
                entry.standard_reasons.reason = *ffi && entry.reason == FFI_REASON;
                entry.standard_reasons.permanent_reason =
                    *ffi && entry.permanent_reason.as_deref() == Some(FFI_PERMANENT_REASON);
            }
            kept.push(entry);
        }
        kept.extend(new.remove(&file).unwrap_or_default());
        kept.sort_by(|a, b| a.scope.cmp(&b.scope));
        let path = root.join(&file);
        let header = match fs::read_to_string(&path) {
            Ok(text) => header_of(&text),
            Err(_) => default_header(
                kept.first()
                    .and_then(|e| e.vendor.as_deref())
                    .unwrap_or(crate::config::LUNAR_VENDOR),
            ),
        };
        if kept.is_empty() {
            out.insert(file, None);
            continue;
        }
        let text = render_unsafe(&header, &kept);
        let text = lunar_style::fix(&text).with_context(|| format!("cannot lay out {file}"))?;
        out.insert(file, Some(text));
    }
    Ok(out)
}

/// The comment lines at the top of an entry file, up to the first other line.
fn header_of(text: &str) -> String {
    text.lines()
        .take_while(|line| line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn default_header(vendor: &str) -> String {
    format!(
        "# Source-level unsafe budgets of the {vendor} vendor features (check = \"unsafe\").\n\
         # \"lunar vendor bless\" writes the counts; review its diff. Entry format and counting\n\
         # rules: docs/en/spec/allow.md in the build repository.\n"
    )
}

/// A TOML basic string, or a literal string when `text` has a backslash and no quote.
fn toml_string(text: &str) -> String {
    if text.contains('\\') && !text.contains('\'') && !text.contains('\n') {
        return format!("'{text}'");
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The entry file with `header` and the budget entries `entries`, in the house style: keys
/// in alphabetical order, one blank line between entries.
fn render_unsafe(header: &str, entries: &[Entry]) -> String {
    let mut text = header.to_string();
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str("budget = [\n");
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            text.push('\n');
        }
        text.push_str("  {\n");
        text.push_str(&format!("    check = {},\n", toml_string(&entry.check)));
        let expires = match entry.expires {
            Expiry::Never => allow::NEVER.to_string(),
            Expiry::On(date) => date.to_string(),
        };
        text.push_str(&format!("    expires = {},\n", toml_string(&expires)));
        text.push_str("    items = {\n");
        for (file, count) in &entry.items {
            text.push_str(&format!("      {} = {count},\n", toml_string(file)));
        }
        text.push_str("    },\n");
        if let Some(permanent) = &entry.permanent_reason
            && !entry.standard_reasons.permanent_reason
        {
            text.push_str(&format!(
                "    permanent_reason = {},\n",
                toml_string(permanent)
            ));
        }
        if !entry.standard_reasons.reason {
            text.push_str(&format!("    reason = {},\n", toml_string(&entry.reason)));
        }
        if let Some(reviewed) = entry.reviewed {
            text.push_str(&format!("    reviewed = \"{reviewed}\",\n"));
        }
        text.push_str(&format!("    scope = {},\n", toml_string(&entry.scope)));
        text.push_str("  },\n");
    }
    text.push_str("]\n");
    text
}

/// The new golden of feature `id` (`Some(None)`: remove it, `None`: nothing to write),
/// with the review dates of the old one for unchanged pins and `today` for new or changed
/// ones, or for every pin when `renew`.
fn crc_golden(
    root: &Path,
    id: &str,
    renew: bool,
    today: Date,
    problems: &mut Vec<String>,
) -> Result<Option<Option<String>>> {
    let dir = root.join(id);
    let sites = match crc_pins::scan_dir(&dir) {
        Ok(sites) => sites,
        Err(err) => {
            problems.push(format!("{id}: cannot read the C sources: {err:#}"));
            return Ok(None);
        }
    };
    let path = dir.join(crc_pins::FILE);
    // The review history must be clear: bless reads the golden as the check does and
    // does not guess a date for a line that the check refuses.
    let old: BTreeMap<Pin, Date> = match fs::read_to_string(&path) {
        Ok(text) => match crc_pins::review_dates(&text) {
            Ok(dates) => dates,
            Err(errors) => {
                for (line, message) in errors {
                    problems.push(format!(
                        "{id}/{}:{line}: {message}; fix the line by hand, keeping the date it was last reviewed",
                        crc_pins::FILE
                    ));
                }
                return Ok(None);
            }
        },
        Err(_) if !path.exists() => BTreeMap::new(),
        Err(err) => {
            problems.push(format!("{id}: cannot read {}: {err}", crc_pins::FILE));
            return Ok(None);
        }
    };
    let mut pins = BTreeMap::new();
    for (file, site) in sites {
        let Some(crc) = site.crc else {
            problems.push(format!(
                "{id}/{file}:{}: ANDROID_KABI_CRC_PIN({}, ...) does not write its CRC as a hex literal",
                site.line, site.symbol
            ));
            continue;
        };
        let pin = Pin {
            symbol: site.symbol,
            crc,
        };
        let reviewed = match old.get(&pin) {
            Some(date) if !renew => *date,
            _ => today,
        };
        pins.insert(pin, reviewed);
    }
    let text = crc_pins::render(&pins);
    if text.is_none() && !path.exists() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// The new ABI surface golden of `feature` (`Some(None)`: remove it, `None`: nothing to
/// write): the nodes its sources create ([`abi_surface::scan`]), the Rust ones as its
/// source facts give them.
fn surface_golden(
    root: &Path,
    feature: &IndexedFeature,
    problems: &mut Vec<String>,
) -> Option<Option<String>> {
    let id = &feature.id;
    let dir = root.join(id);
    let facts = match feature
        .facts()
        .and_then(|facts| Ok((facts, facts.checked()?)))
    {
        Ok(facts) => facts,
        Err(err) => {
            problems.push(format!("{id}: {err:#}"));
            return None;
        }
    };
    let build = match crate::build::manifest::read_build(&dir, facts.0) {
        Ok(build) => build,
        Err(err) => {
            problems.push(format!("{id}: cannot read the build spec: {err:#}"));
            return None;
        }
    };
    let checked = facts.1;
    let mut unreadable = Vec::new();
    let sites = abi_surface::scan(
        &feature.paths,
        Some(&build),
        checked.abi,
        checked.params,
        checked.crates,
        |path| match fs::read(dir.join(path)) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(err) => {
                unreadable.push(format!("{id}/{path}: {err}"));
                None
            }
        },
    );
    if !unreadable.is_empty() {
        problems.extend(unreadable);
        return None;
    }
    let nodes = sites.into_iter().map(|site| site.node).collect();
    let text = abi_surface::render(&nodes);
    // `symlink_metadata`: a dangling symbolic link is a golden to remove (and refused).
    // Only `NotFound` means there is no golden; any other error is a refusal.
    if text.is_none() {
        match fs::symlink_metadata(dir.join(abi_surface::FILE)) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                problems.push(format!("{id}/{}: {err}", abi_surface::FILE));
                return None;
            }
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests;
