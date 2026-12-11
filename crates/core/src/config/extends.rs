// SPDX-License-Identifier: Apache-2.0
//! Reading `profiles/` and merging the `extends` chain of each profile.
//!
//! A profile names one other profile in `extends` (its parent, a path under
//! `profiles/` such as `test/sched-base`); the parent may extend another,
//! up to [`MAX_CHAIN`] files. The merge goes from the base of the chain to
//! the profile, the same way the board layers merge:
//! - a scalar the child writes (`source`, `device`, `stock`, `flavor`,
//!   `tag`, `uname`, `targets`) replaces the parent's. A tag that matches
//!   one source can supply `source` even when the parent used another one;
//! - a table (`defconfig`, `cmdline`, `release`, `unsafe`, `package.ak3`)
//!   merges by key, the child's value winning; a key keeps its place;
//! - `features`: every file that lists features writes them the same way
//!   (a table or an array). A table merges by ID; an array takes the
//!   parent's entries, then the child's new ones. A feature keeps the place
//!   of the first file listing it, the last mode written wins and
//!   `config`/`params` merge by key;
//! - `patches`: the parent's
//!   entries, then the child's new ones; the deprecated `config` lines
//!   follow one another (a later line for a symbol wins, as in a build);
//! - `exclude` removes the named features of the profiles before it from
//!   the merged list. With `device`, the merged `exclude` also applies to
//!   the device layers (each file of the chain is a profile layer there).
//!
//! `name` and `extends` are each file's own.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use super::features::{FeatureEntry, FeatureSet, Lines, Setting};
use super::profile::{ProfileConfig, is_profile_name, profile_file};
use super::{Profile, Repo, Source};
use crate::build::problem::codes;
use crate::infra::error::{ConfigError, location};

/// The most files an `extends` chain may have, including the profile itself.
pub const MAX_CHAIN: usize = 5;

/// The directory of the profiles, relative to the project root.
pub const PROFILES_DIR: &str = "profiles";

const ITEM_KEYS: &[&str] = &["features", "cmdline", "uname"];

/// Reads every `profiles/**/*.toml` and merges each profile's `extends`
/// chain; a file that cannot be read or merged is reported in `problems`
/// and left out.
pub(crate) fn load(root: &Path, problems: &mut Vec<String>) -> BTreeMap<String, Profile> {
    let mut written: BTreeMap<String, Profile> = BTreeMap::new();
    // Profiles whose file exists but cannot be read.
    let mut unreadable: BTreeSet<String> = BTreeSet::new();
    for name in profile_names(root, problems) {
        let file = profile_file(&name);
        let text = match fs::read_to_string(root.join(&file)) {
            Ok(text) => text,
            Err(err) => {
                problems.push(format!("{file}: cannot read: {err}"));
                unreadable.insert(name);
                continue;
            }
        };
        match parse(&text) {
            Ok(profile) => {
                written.insert(name, profile);
            }
            Err(err) => {
                problems.push(format!("{file}: {}", err.to_string().trim_end()));
                unreadable.insert(name);
            }
        }
    }
    let mut profiles = BTreeMap::new();
    for name in written.keys() {
        match chain(&written, &unreadable, name) {
            Ok(chain) => {
                let parts: Vec<Profile> = chain.iter().map(|n| written[*n].clone()).collect();
                let mut file_problems = Vec::new();
                let profile = merge(parts, &mut file_problems);
                let file = profile_file(name);
                problems.extend(file_problems.into_iter().map(|p| format!("{file}: {p}")));
                profiles.insert(name.clone(), profile);
            }
            Err(problem) => problems.push(format!("{}: {problem}", profile_file(name))),
        }
    }
    profiles
}

/// A profile file as written, with its lines and written keys. A
/// top-level table that lunar does not read itself is kept as written in
/// [`Profile::tables`], for the plugin that claims it; any other unknown
/// key is an error.
pub(crate) fn parse(text: &str) -> Result<Profile, toml::de::Error> {
    let written = written_keys(toml::de::DeTable::parse(text)?.get_ref());
    let claimable = |key: &str| !crate::plugin::keys::RESERVED_TABLES.contains(&key);
    let (mut profile, claimed): (Profile, _) = parse_claimed(text, &claimable)?;
    profile.tables = claimed.tables;
    profile.table_offsets = claimed.offsets;
    // The lines of the values, for `lunar profile show --origin`.
    profile.lines = Lines::new(text);
    profile.written = written;
    Ok(profile)
}

/// Parses `text` as a `T`, without the top-level tables whose name
/// `claimable` accepts: those are returned as written, with their spans,
/// for the plugins that claim them.
pub(crate) fn parse_claimed<T: serde::de::DeserializeOwned>(
    text: &str,
    claimable: &dyn Fn(&str) -> bool,
) -> Result<(T, crate::plugin::keys::WrittenTables), toml::de::Error> {
    use serde::Deserialize as _;
    let root = toml::de::DeTable::parse(text)?;
    let claimed = |key: &str, value: &toml::de::DeValue<'_>| value.is_table() && claimable(key);
    let mut written = crate::plugin::keys::WrittenTables::default();
    if !root
        .get_ref()
        .iter()
        .any(|(key, value)| claimed(key.get_ref(), value.get_ref()))
    {
        return Ok((toml::from_str(text)?, written));
    }
    let span = root.span();
    let mut kept = toml::de::DeTable::new();
    let mut tables = Vec::new();
    for (key, value) in root.into_inner() {
        if claimed(key.get_ref(), value.get_ref()) {
            tables.push((key.get_ref().to_string(), key.span().start, value));
        } else {
            kept.insert(key, value);
        }
    }
    let with_input = |mut err: toml::de::Error| {
        err.set_input(Some(text));
        err
    };
    let value = T::deserialize(toml::de::Deserializer::from(toml::Spanned::new(span, kept)))
        .map_err(with_input)?;
    for (name, offset, table) in tables {
        let entries = BTreeMap::<String, toml::Spanned<toml::Value>>::deserialize(
            toml::de::ValueDeserializer::from(table),
        )
        .map_err(with_input)?;
        written.offsets.insert(name.clone(), offset);
        written.tables.insert(name, entries);
    }
    Ok((value, written))
}

/// The names of the profile files under `profiles/`, in name order: the
/// path of each `*.toml` file without the extension. Directories and files
/// whose name starts with `.`, and links to directories, are skipped.
fn profile_names(root: &Path, problems: &mut Vec<String>) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let path = root.join(PROFILES_DIR).join(&dir);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(err) if dir.is_empty() && err.kind() == std::io::ErrorKind::NotFound => {
                return names;
            }
            Err(err) => {
                problems.push(format!(
                    "{PROFILES_DIR}/{dir}: cannot read directory: {err}"
                ));
                continue;
            }
        };
        for entry in entries.filter_map(Result::ok) {
            let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if file_name.starts_with('.') {
                continue;
            }
            let relative = if dir.is_empty() {
                file_name.clone()
            } else {
                format!("{dir}/{file_name}")
            };
            let path = entry.path();
            // A link to a directory is not followed (it could loop).
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(relative);
            } else if path.is_file()
                && let Some(name) = relative.strip_suffix(".toml")
            {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

/// The byte offsets of the written keys, down to the values that are not
/// tables or that [`ITEM_KEYS`] treats as a single value.
fn written_keys(table: &toml::de::DeTable<'_>) -> BTreeMap<String, usize> {
    fn walk(prefix: &str, table: &toml::de::DeTable<'_>, out: &mut BTreeMap<String, usize>) {
        for (key, value) in table {
            let dotted = format!("{prefix}{}", key.get_ref());
            if let Some(inner) = value.get_ref().as_table()
                && !ITEM_KEYS.contains(&dotted.as_str())
            {
                walk(&format!("{dotted}."), inner, out);
            } else {
                out.insert(dotted, key.span().start);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk("", table, &mut out);
    out
}

pub(crate) fn source_for_tag<'a>(
    tag: &str,
    sources: &'a BTreeMap<String, Source>,
) -> Option<&'a str> {
    if tag == "latest" {
        return None;
    }
    let mut matches = sources.iter().filter(|(_, source)| {
        matches!(&source.repo, Repo::Git { tag_glob: Some(glob), .. }
            if crate::source::glob_match(glob, tag))
    });
    let (id, _) = matches.next()?;
    matches.next().is_none().then_some(id.as_str())
}

pub(crate) fn resolve_source<'a>(
    name: &str,
    parts: &'a [Profile],
    sources: &'a BTreeMap<String, Source>,
) -> Result<&'a str, ConfigError> {
    let mut source = "";
    let mut tag = "latest";
    let mut derived = None;
    for part in parts {
        if part.written.contains_key("tag") {
            tag = &part.tag;
            derived = source_for_tag(tag, sources);
        }
        if part.written.contains_key("source") {
            source = &part.source;
        } else if let Some(derived) = derived {
            source = derived;
        }
    }
    if let Some(part) = parts.last()
        && part.written.contains_key("source")
        && let Some(derived) = derived
        && part.source != derived
    {
        let at = location(
            profile_file(name),
            part.written_line("source"),
            Some("source"),
        );
        return Err(ConfigError::new(format!(
            "{at}: tag {tag:?} belongs to source {derived:?}, but source {source:?} is written"
        ))
        .with_code(codes::E_DERIVED)
        .with_at(at)
        .with_hint(
            "omit source to use the source matched by tag, or choose a tag for the intended source",
        )
        .with_next(format!("lunar profile show {name}")));
    }
    Ok(source)
}

/// The names of the chain of `name`, the base first.
fn chain<'a>(
    written: &'a BTreeMap<String, Profile>,
    unreadable: &BTreeSet<String>,
    name: &'a str,
) -> Result<Vec<&'a str>, String> {
    let mut chain = vec![name];
    let mut current = name;
    while let Some(parent) = written[current].extends.as_deref() {
        if !is_profile_name(parent) {
            return Err(format!(
                "extends {parent:?} is not a profile name (names under profiles/ without .toml, such as test/sched-base)"
            ));
        }
        if chain.contains(&parent) {
            return Err(format!(
                "extends forms a cycle: {} -> {parent}",
                chain.join(" -> ")
            ));
        }
        let Some((parent, _)) = written.get_key_value(parent) else {
            return Err(if unreadable.contains(parent) {
                format!("extends {parent:?}, which cannot be read (see its own problem)")
            } else {
                format!(
                    "extends {parent:?}, but {} does not exist",
                    profile_file(parent)
                )
            });
        };
        chain.push(parent);
        if chain.len() > MAX_CHAIN {
            return Err(format!(
                "extends chain {} has more than {MAX_CHAIN} profiles",
                chain.join(" -> ")
            ));
        }
        current = parent;
    }
    chain.reverse();
    Ok(chain)
}

/// The profile of the chain `parts` (the base first), with the parts kept
/// for the origin of each item. Problems of the chain go to `problems`.
pub(crate) fn merge(parts: Vec<Profile>, problems: &mut Vec<String>) -> Profile {
    let Some(own) = parts.last() else {
        unreachable!("a chain has at least one profile");
    };
    if parts.len() == 1 {
        let mut profile = own.clone();
        profile.parts = parts;
        return profile;
    }
    check_own_lists(own, problems);
    check_exclude(&parts, problems);
    check_feature_forms(&parts, problems);
    let mut merged = parts[0].clone();
    for part in &parts[1..] {
        let has = |key: &str| part.written.contains_key(key);
        if has("device") {
            merged.device = part.device.clone();
        }
        if has("stock") {
            merged.stock = part.stock.clone();
        }
        if has("source") {
            merged.source = part.source.clone();
        }
        if has("flavor") {
            merged.flavor = part.flavor;
        }
        if has("tag") {
            merged.tag = part.tag.clone();
        }
        if has("uname") {
            merged.uname = part.uname.clone();
        }
        if has("release.name") {
            merged.release = part.release.clone();
        }
        if has("targets") {
            merged.targets = part.targets.clone();
        }
        for (key, value) in &part.unsafe_keys {
            merge_raw(&mut merged.unsafe_keys, key, value);
        }
        for (table, entries) in &part.tables {
            let merged_table = merged.tables.entry(table.clone()).or_default();
            for (key, value) in entries {
                merge_raw(merged_table, key, value);
            }
        }
        if let Some(ak3) = &part.package.ak3 {
            let merged_ak3 = merged.package.ak3.get_or_insert_with(Default::default);
            if has("package.ak3.kernel_string") {
                merged_ak3.kernel_string = ak3.kernel_string.clone();
            }
            if has("package.ak3.image") {
                merged_ak3.image = ak3.image;
            }
        }
        if part.module_groups.is_some() {
            merged.module_groups = part.module_groups.clone();
        }
        merged.exclude = append_new(&merged.exclude, &part.exclude);
        merged.patches = append_new(&merged.patches, &part.patches);
        if part.config.written() {
            let mut lines = merged.config.to_vec();
            lines.extend(part.config.iter().cloned());
            merged.config = ProfileConfig::from(lines);
        }
        for (key, value) in &part.cmdline {
            merged.cmdline.insert(key.clone(), value.clone());
        }
    }
    merged.defconfig = merged_defconfig(&parts);
    merged.features = merged_features(&parts);
    merged.excluded_origins = excluded_origins(&parts);
    merged.name = own.name.clone();
    merged.extends = own.extends.clone();
    merged.written = own.written.clone();
    // The values come from several files: the lines are the parts'.
    merged.lines = Lines::default();
    merged.parts = parts;
    merged
}

/// Merges a value of a registered key as written into `merged`, for what
/// a profile shows before the check: lists append their new entries,
/// anything else replaces. The check merges each key by the rule of the
/// plugin that registers it, from the parts.
fn merge_raw(
    merged: &mut BTreeMap<String, toml::Spanned<toml::Value>>,
    key: &str,
    value: &toml::Spanned<toml::Value>,
) {
    match (merged.get_mut(key), value.get_ref()) {
        (Some(current), toml::Value::Array(new)) if current.get_ref().is_array() => {
            if let toml::Value::Array(items) = current.get_mut() {
                for item in new {
                    if !items.contains(item) {
                        items.push(item.clone());
                    }
                }
            }
        }
        _ => {
            merged.insert(key.to_string(), value.clone());
        }
    }
}

/// The lists of the profile's own file that name an entry twice; the
/// merge drops the repeat, so [`Profile::validate`] would not see it.
fn check_own_lists(own: &Profile, problems: &mut Vec<String>) {
    let lists = [
        (
            "features",
            own.features
                .entries()
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
        ),
        ("exclude", own.exclude.iter().map(String::as_str).collect()),
        ("patches", own.patches.iter().map(String::as_str).collect()),
    ];
    for (key, names) in lists {
        for (index, name) in names.iter().enumerate() {
            if names[..index].contains(name) {
                problems.push(format!("{key} lists {name:?} more than once"));
            }
        }
    }
}

/// `exclude` of a chain removes features of the files before it: an entry
/// that names none is a problem without `device` (with `device` it may
/// name a feature of the device layers), and so is a feature a later file
/// lists again.
fn check_exclude(parts: &[Profile], problems: &mut Vec<String>) {
    let has_device = parts.iter().any(|p| p.device.is_some());
    for (index, part) in parts.iter().enumerate() {
        let before = &parts[..index];
        for name in &part.exclude {
            if part.features.entry(name).is_some() {
                problems.push(format!(
                    "{} lists feature {name} and excludes it",
                    part.file()
                ));
            } else if !has_device && !before.iter().any(|p| p.features.entry(name).is_some()) {
                problems.push(format!(
                    "{}: exclude {name} matches no feature of the profiles it extends (write the name the way they list it)",
                    part.file()
                ));
            }
        }
        for entry in part.features.entries() {
            if let Some(by) = before
                .iter()
                .find(|p| p.exclude.iter().any(|e| e == &entry.name))
            {
                problems.push(format!(
                    "{} lists feature {}, which {} excludes; drop it from that exclude or from this list",
                    part.file(),
                    entry.name,
                    by.file()
                ));
            }
        }
    }
}

/// Every file of a chain that lists features writes them the same way: a
/// table and an array have different orders and only a table holds
/// `config` and `params`.
fn check_feature_forms(parts: &[Profile], problems: &mut Vec<String>) {
    let listing: Vec<&Profile> = parts
        .iter()
        .filter(|p| !p.features.entries().is_empty())
        .collect();
    let tables: Vec<String> = listing
        .iter()
        .filter(|p| p.features.is_table())
        .map(|p| p.file())
        .collect();
    if !tables.is_empty() && tables.len() != listing.len() {
        let arrays: Vec<String> = listing
            .iter()
            .filter(|p| !p.features.is_table())
            .map(|p| p.file())
            .collect();
        problems.push(format!(
            "features are a table in {} and an array in {}: write them the same way in every profile of the extends chain",
            tables.join(", "),
            arrays.join(", ")
        ));
    }
}

/// `base`, then the entries of `added` it does not have, in order.
fn append_new(base: &[String], added: &[String]) -> Vec<String> {
    let mut out = base.to_vec();
    for entry in added {
        if !out.contains(entry) {
            out.push(entry.clone());
        }
    }
    out
}

/// The `[defconfig]` of the chain: the base's values in written order, a
/// symbol a later file sets again taking its value in place, then each
/// later file's new symbols in its written order. The spans of the result
/// only order it; the lines are the parts' ([`Profile::defconfig_origin`]).
fn merged_defconfig(parts: &[Profile]) -> super::device::Defconfig {
    let mut order: Vec<(String, String)> = Vec::new();
    for part in parts {
        let mut values: Vec<_> = part.defconfig.iter().collect();
        values.sort_by_key(|(_, value)| value.span().start);
        for (symbol, value) in values {
            match order.iter_mut().find(|(s, _)| s == symbol) {
                Some(existing) => existing.1 = value.get_ref().clone(),
                None => order.push((symbol.clone(), value.get_ref().clone())),
            }
        }
    }
    order
        .into_iter()
        .enumerate()
        .map(|(index, (symbol, value))| (symbol, toml::Spanned::new(index..index + 1, value)))
        .collect()
}

/// The `features` of the chain (see the module documentation), without
/// the features an `exclude` of the chain names. With both forms (a
/// problem, [`check_feature_forms`]) the result is an array, table entries
/// first, like the board layers.
fn merged_features(parts: &[Profile]) -> FeatureSet {
    let listing: Vec<&Profile> = parts
        .iter()
        .filter(|p| !p.features.entries().is_empty())
        .collect();
    let table = !listing.is_empty() && listing.iter().all(|p| p.features.is_table());
    let mut order: Vec<&str> = listing
        .iter()
        .filter(|p| p.features.is_table())
        .flat_map(|p| p.features.entries().iter().map(|e| e.name.as_str()))
        .collect::<BTreeSet<&str>>()
        .into_iter()
        .collect();
    for part in listing.iter().filter(|p| !p.features.is_table()) {
        for entry in part.features.entries() {
            if !order.contains(&entry.name.as_str()) {
                order.push(&entry.name);
            }
        }
    }
    let excluded: BTreeSet<&str> = parts
        .iter()
        .flat_map(|p| p.exclude.iter().map(String::as_str))
        .collect();
    let entries = order
        .into_iter()
        .filter(|name| !excluded.contains(name))
        .filter_map(|name| {
            let mut merged: Option<FeatureEntry> = None;
            for entry in parts.iter().filter_map(|p| p.features.entry(name)) {
                let Some(merged) = &mut merged else {
                    merged = Some(entry.clone());
                    continue;
                };
                if entry.mode.is_some() {
                    merged.mode = entry.mode;
                    merged.mode_offset = entry.mode_offset;
                }
                merge_settings(&mut merged.config, &entry.config);
                merge_settings(&mut merged.params, &entry.params);
            }
            merged
        })
        .collect();
    FeatureSet::new(table, entries)
}

/// The file and line of the first entry of each feature of the chain
/// that an `exclude` of the chain names, by name.
fn excluded_origins(parts: &[Profile]) -> BTreeMap<String, (String, Option<usize>)> {
    let mut origins = BTreeMap::new();
    for name in parts.iter().flat_map(|p| &p.exclude) {
        let first = parts.iter().find_map(|part| {
            let entry = part.features.entry(name)?;
            Some((part.file(), part.lines.line(entry.offset)))
        });
        if let Some(origin) = first {
            origins.entry(name.clone()).or_insert(origin);
        }
    }
    origins
}

/// A key `settings` sets again takes its value in place; new keys follow.
fn merge_settings(merged: &mut Vec<Setting>, settings: &[Setting]) {
    for setting in settings {
        match merged.iter_mut().find(|m| m.key == setting.key) {
            Some(existing) => *existing = setting.clone(),
            None => merged.push(setting.clone()),
        }
    }
}

#[cfg(test)]
#[path = "extends_tests.rs"]
mod tests;
