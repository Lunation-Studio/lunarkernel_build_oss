// SPDX-License-Identifier: Apache-2.0
//! `[inspect]` of plugin.toml: what lunar looks for in the objects and the
//! image of a build for the plugin that answers the `inspect` stage, the
//! Rust runtime provider's plugin.
//!
//! `markers` name the sections and symbol prefixes that only objects
//! built against the plugin's runtime hold: a built unit outside the
//! runtime's scope that has one, or a build in which the plugin did not
//! run and an object or the image has one, uses the runtime's ABI
//! unchecked, and lunar refuses it ([`crate::kmi::markers`]). `dwarf`
//! names the symbol prefixes of the objects whose DWARF text lunar prints
//! for the signature gate. A vendor's `lunar vendor lock` copies the table
//! into the plugin's lock row, as it copies `[gates]`, so that a locked
//! run looks for the markers that were reviewed.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use anyhow::Result;

use super::Manifest;
use super::api::Stage;
use crate::build::index::VendorIndex;
use crate::build::problem::codes;
use crate::build::rust_runtime::Runtime;
use crate::config::Project;
use crate::infra::error::ConfigError;

/// `[inspect]` of plugin.toml.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectTable {
    /// The objects whose DWARF text the signature gate reads.
    pub dwarf: Symbols,
    pub markers: Markers,
}

/// A list of symbol prefixes.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Symbols {
    /// Prefixes of the names of defined symbols, each once.
    pub symbols: Vec<String>,
}

/// The markers of the runtime's ABI.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Markers {
    /// What an object (`.o`, `.ko`) of a built unit holds.
    pub objects: ObjectMarkers,
    /// What the linked image holds.
    pub image: Symbols,
}

/// The markers of an object.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectMarkers {
    /// Section names, matched whole.
    pub sections: Vec<String>,
    /// Prefixes of the names of defined symbols.
    pub symbols: Vec<String>,
}

impl InspectTable {
    /// `{dwarf: a, b; objects: sections [..] symbols [..]; image: symbols
    /// [..]}`, as a message about a lock row shows it.
    pub fn describe(&self) -> String {
        format!(
            "{{dwarf: [{}]; objects: sections [{}] symbols [{}]; image: symbols [{}]}}",
            self.dwarf.symbols.join(", "),
            self.markers.objects.sections.join(", "),
            self.markers.objects.symbols.join(", "),
            self.markers.image.symbols.join(", ")
        )
    }
}

/// Whether `name` may be a section name or a symbol prefix of `[inspect]`:
/// not empty, of `[A-Za-z0-9_.]` alone.
pub fn valid_marker(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

/// The problems of `[inspect]` of `manifest` that need nothing but the
/// file, one line each: the table is there exactly when `hooks` lists
/// `inspect`, and it has none of [`table_problems`].
pub fn manifest_problems(manifest: &Manifest) -> Vec<String> {
    let mut problems = Vec::new();
    let hooked = manifest.hooks.contains(&Stage::Inspect);
    let Some(table) = &manifest.inspect else {
        if hooked {
            problems.push(
                "hooks lists inspect, which needs [inspect]: the markers of the runtime's ABI in objects and the image, and the symbols that select the objects whose DWARF text the signature gate reads".to_string(),
            );
        }
        return problems;
    };
    if !hooked {
        problems.push(
            "[inspect] needs inspect in hooks: only a plugin that answers inspect has its markers"
                .to_string(),
        );
    }
    problems.extend(table_problems(table));
    problems
}

/// The problems of the table `table`, of a plugin.toml or a lock row, one
/// line each: both groups of markers and `dwarf` list something; every
/// name is of `[A-Za-z0-9_.]` and listed once; and every prefix of `dwarf`
/// is one of the objects' symbol markers.
pub fn table_problems(table: &InspectTable) -> Vec<String> {
    let mut problems = Vec::new();
    if table.dwarf.symbols.is_empty() {
        problems.push(
            "inspect.dwarf.symbols lists no symbol: lunar hands the signature gate the DWARF text of the objects that define one".to_string(),
        );
    }
    let objects = &table.markers.objects;
    if objects.sections.is_empty() && objects.symbols.is_empty() {
        problems.push(
            "inspect.markers.objects lists no section and no symbol: lunar looks for them in every object outside the runtime's scope".to_string(),
        );
    }
    if table.markers.image.symbols.is_empty() {
        problems.push(
            "inspect.markers.image lists no symbol: lunar looks for them in the image of a build without the plugin".to_string(),
        );
    }
    for (at, list) in [
        ("inspect.dwarf.symbols", &table.dwarf.symbols),
        ("inspect.markers.objects.sections", &objects.sections),
        ("inspect.markers.objects.symbols", &objects.symbols),
        (
            "inspect.markers.image.symbols",
            &table.markers.image.symbols,
        ),
    ] {
        let mut seen = BTreeSet::new();
        for name in list {
            if !valid_marker(name) {
                problems.push(format!(
                    "{at}: {name:?} must be a name of [A-Za-z0-9_.], not empty"
                ));
            } else if !seen.insert(name.as_str()) {
                problems.push(format!("{at} lists {name} more than once"));
            }
        }
    }
    for symbol in &table.dwarf.symbols {
        if !objects.symbols.contains(symbol) {
            problems.push(format!(
                "inspect.dwarf.symbols lists {symbol}, which inspect.markers.objects.symbols does not: an object with DWARF to read carries the runtime's ABI"
            ));
        }
    }
    problems
}

/// `[inspect]` of the plugin of `runtime`, read without running it, for a
/// build in which the plugin does not run (no planned feature is in the
/// runtime's scope) but whose objects lunar scans for its markers: from
/// the plugin's row in lunar.lock for a locked vendor (`index` read from a
/// commit, [`locked_markers`]), from its plugin.toml in the working tree
/// otherwise. A plugin whose row or file has no table is `E-PROV`: lunar
/// would not know what to look for.
pub fn markers_of(
    project: &Project,
    index: &VendorIndex,
    runtime: &Runtime,
) -> Result<InspectTable> {
    let name = runtime.plugin();
    // The plugin's repository is that of the vendor that declares it.
    let repo = index.repository_of_vendor(&runtime.vendor);
    let entry = super::vendor::repository_entry(project, index, repo)?;
    let Some(root) = index.dir_of(repo) else {
        let lock = crate::config::lock::Lock::load(&project.root)?;
        let from = format!("vendor:{}", entry.id);
        let row = lock
            .plugins
            .iter()
            .find(|p| p.name == name && p.from == from);
        return locked_markers(row, index, runtime);
    };
    let declared = crate::build::vendor_manifest::plugin_dirs(&index.vendors)
        .into_iter()
        .find(|(owner, path)| {
            owner.id() == runtime.vendor && path.rsplit('/').next() == Some(name)
        });
    let Some((_, path)) = declared else {
        return Err(no_markers(
            runtime,
            format!("vendor {} declares no plugin {name}", runtime.vendor),
        ));
    };
    let file = format!("{path}/{}", super::MANIFEST_FILE);
    let bytes = super::vendor::read_working_manifest(root, &file, entry, name)
        .map_err(anyhow::Error::from)?;
    let Some(bytes) = bytes else {
        return Err(no_markers(
            runtime,
            format!("the working tree has no {file}"),
        ));
    };
    let label = std::path::PathBuf::from(format!("vendor {}: {path}", runtime.vendor));
    let manifest = super::discover::check_named(&label, name, &String::from_utf8_lossy(&bytes))?;
    manifest
        .inspect
        .ok_or_else(|| no_markers(runtime, format!("its {file} has no [inspect]")))
}

/// The `E-PROV` error of a plugin of `runtime` whose markers lunar cannot
/// look for, because of `why`.
fn no_markers(runtime: &Runtime, why: String) -> anyhow::Error {
    ConfigError::new(format!(
        "{} {} provides rust_runtime with plugin {}, but {why}; lunar looks for the markers of [inspect] in the objects of a build in which the plugin does not run",
        codes::E_PROV,
        runtime.feature,
        runtime.plugin()
    ))
    .with_hint("declare [inspect] in the plugin's plugin.toml and run `lunar vendor lock`")
    .into()
}

/// `[inspect]` of `row`, the lock row of the plugin of `runtime`, for a
/// vendor locked at the commit `index` was read from: the row must have a
/// table without [`table_problems`], and the table must be the one the
/// plugin's plugin.toml declares at that commit (`plugin.not_locked`
/// otherwise, as for a plugin that runs), so that lunar looks for the
/// markers that were reviewed.
pub fn locked_markers(
    row: Option<&crate::config::lock::LockedPlugin>,
    index: &VendorIndex,
    runtime: &Runtime,
) -> Result<InspectTable> {
    let lock_file = crate::config::lock::LOCK_FILE;
    let name = runtime.plugin();
    let Some(row) = row else {
        return Err(no_markers(runtime, format!("{lock_file} does not lock it")));
    };
    let Some(table) = row.inspect.clone() else {
        return Err(no_markers(
            runtime,
            format!("its row in {lock_file} has no [inspect]"),
        ));
    };
    if let Some(problem) = table_problems(&table).into_iter().next() {
        return Err(no_markers(
            runtime,
            format!("its row in {lock_file} breaks a rule of [inspect]: {problem}"),
        ));
    }
    // From the repository of the vendor that declares it, never by path.
    let repo = index.repository_of_vendor(&runtime.vendor);
    let commit = index.commit_of(repo).unwrap_or_default();
    let declared =
        super::scan_record::declared_at(index, &runtime.vendor, name, commit, &|file| {
            Ok(index.read_files_in(repo, &[file.to_string()])?.remove(file))
        })?;
    if declared.inspect.as_ref() != Some(&table) {
        let declared = declared
            .inspect
            .as_ref()
            .map_or("no [inspect]".to_string(), |t| {
                format!("[inspect] {}", t.describe())
            });
        return Err(ConfigError::new(format!(
            "{lock_file} locks plugin {name} of {} with [inspect] {}, but its plugin.toml at the locked commit {commit} declares {declared}; run `lunar vendor lock` and review the change",
            row.from,
            table.describe()
        ))
        .with_code("plugin.not_locked")
        .with_why(
            "lunar looks for the markers of [inspect] that lunar.lock records, and only while they are the plugin's at the locked commit",
        )
        .with_hint("lock the vendor again, which locks the plugins its vendor.toml declares, and confirm the change")
        .with_next("lunar vendor lock")
        .into());
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const HEAD: &str = "schema = 1\nname = \"demo\"\nversion = \"1\"\n";
    const ENTRY: &str = "\n[entry]\nexec = [\"run.py\"]\n";
    const GATES: &str = "\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\"], units = \"built\" },\n]\n";
    const TABLE: &str = "\n[inspect]\ndwarf = { symbols = [\"lunar_rust_vh_\"] }\nmarkers = { image = { symbols = [\"lunar_rust_vh_\"] }, objects = { sections = [\".rodata..lunar_kcfi\"], symbols = [\"lunar_rust_vh_\", \"lunar_hook.\"] } }\n";

    fn manifest(text: &str) -> anyhow::Result<Manifest> {
        super::super::discover::check(Path::new("/p/demo"), text)
    }

    fn message(text: &str) -> String {
        format!("{:#}", manifest(text).unwrap_err())
    }

    fn inspect(table: &str) -> String {
        format!("{HEAD}hooks = [\"inspect\"]\n{ENTRY}{GATES}{table}")
    }

    #[test]
    fn an_inspect_plugin_lists_its_markers() {
        let parsed = manifest(&inspect(TABLE)).unwrap();
        let table = parsed.inspect.unwrap();
        assert_eq!(table.dwarf.symbols, ["lunar_rust_vh_"]);
        assert_eq!(table.markers.objects.sections, [".rodata..lunar_kcfi"]);
        assert_eq!(table.markers.image.symbols, ["lunar_rust_vh_"]);
        assert_eq!(
            table.describe(),
            "{dwarf: [lunar_rust_vh_]; objects: sections [.rodata..lunar_kcfi] symbols [lunar_rust_vh_, lunar_hook.]; image: symbols [lunar_rust_vh_]}"
        );
    }

    #[test]
    fn the_table_and_the_hook_go_together() {
        assert!(message(&inspect("")).contains("hooks lists inspect, which needs [inspect]"));
        let without_hook = format!("{HEAD}hooks = [\"plan\"]\n{ENTRY}{TABLE}");
        assert!(message(&without_hook).contains("[inspect] needs inspect in hooks"));
    }

    #[test]
    fn markers_are_checked() {
        for (table, expected) in [
            (
                TABLE.replace("sections = [\".rodata..lunar_kcfi\"], symbols = [\"lunar_rust_vh_\", \"lunar_hook.\"]", "sections = [], symbols = []").replace("dwarf = { symbols = [\"lunar_rust_vh_\"] }", "dwarf = { symbols = [] }"),
                "inspect.markers.objects lists no section and no symbol",
            ),
            (
                TABLE.replace("image = { symbols = [\"lunar_rust_vh_\"] }", "image = { symbols = [] }"),
                "inspect.markers.image lists no symbol",
            ),
            (
                TABLE.replace("\".rodata..lunar_kcfi\"", "\".rodata lunar\""),
                "inspect.markers.objects.sections: \".rodata lunar\" must be a name of [A-Za-z0-9_.]",
            ),
            (
                TABLE.replace("\"lunar_hook.\"", "\"lunar-hook\""),
                "inspect.markers.objects.symbols: \"lunar-hook\" must be a name",
            ),
            (
                TABLE.replace("\"lunar_hook.\"", "\"\""),
                "inspect.markers.objects.symbols: \"\" must be a name",
            ),
            (
                TABLE.replace("\"lunar_hook.\"", "\"lunar_rust_vh_\""),
                "inspect.markers.objects.symbols lists lunar_rust_vh_ more than once",
            ),
            (
                TABLE.replace("dwarf = { symbols = [\"lunar_rust_vh_\"] }", "dwarf = { symbols = [] }"),
                "inspect.dwarf.symbols lists no symbol",
            ),
            (
                TABLE.replace("dwarf = { symbols = [\"lunar_rust_vh_\"] }", "dwarf = { symbols = [\"__lunar_rs_\"] }"),
                "inspect.dwarf.symbols lists __lunar_rs_, which inspect.markers.objects.symbols does not",
            ),
        ] {
            let got = message(&inspect(&table));
            assert!(got.contains(expected), "{table}: {got}");
        }
        // Keys the table does not have, and a missing group.
        for table in [
            TABLE.replace("dwarf = {", "extra = 1\ndwarf = {"),
            TABLE.replace("dwarf = { symbols = [\"lunar_rust_vh_\"] }\n", ""),
            TABLE.replace("image = { symbols = [\"lunar_rust_vh_\"] }, ", ""),
        ] {
            assert!(manifest(&inspect(&table)).is_err(), "{table}");
        }
    }
}
