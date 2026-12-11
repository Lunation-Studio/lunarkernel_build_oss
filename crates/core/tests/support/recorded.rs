// SPDX-License-Identifier: Apache-2.0
// The source facts that the plugin answered for the sources of the tests,
// recorded in the echo fixture's `recorded.json` by
// `scripts/record-scan-answers.py`. The library's unit tests and the
// integration tests share this file.
//
// Sources without a record fail the test: a test whose sources changed
// would otherwise judge complete empty facts and could pass for the wrong
// reason. A test that means to judge sources the plugin never read opts
// in with [`unrecorded`]. With `LUNAR_RECORD_FACTS` set to a directory,
// every lookup is written there, with a record or without: the script
// records the sources without one (which get complete empty facts
// meanwhile), and `--prune` keeps the records that a run looked up.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::LazyLock;

use lunar_core::plugin::scan_facts;
use lunar_plugin_api::scan::{ScanFacts, ScanRoot, ScanUnit};
use serde::{Deserialize, Serialize};

/// The recorded facts.
const RECORDED_TEXT: &str = include_str!("../fixtures/scan-plugins/lunar-rust-echo/recorded.json");

/// The directory that every lookup is written to.
const RECORD_ENV: &str = "LUNAR_RECORD_FACTS";

/// The extensions of the files whose text the plugin reads.
const READ: [&str; 3] = ["rs", "c", "h"];

/// The crates of the runtime of the tests that build no scan context.
pub const CRATES: [&str; 2] = ["lunar", "lunar_core"];

/// The recorded table: the hash of the plugin sources that answered
/// (`scripts/record-scan-answers.py --check` compares it with a plugin
/// tree) and the answers.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    /// Only the record script reads it.
    #[serde(rename = "plugin_source")]
    _plugin_source: String,
    entries: Vec<Recorded>,
}

/// The facts the plugin answered for one unit: its sources (the files it
/// reads, outside `patches/`), its Rust roots, its bindgen types, the
/// kernel types of its golden, whether it is the runtime provider, the
/// crates of the runtime it was told and the facts of the kinds core
/// takes from it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recorded {
    sources: BTreeMap<String, String>,
    roots: Vec<ScanRoot>,
    crates: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bindgen: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kernel: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    provider: bool,
    facts: ScanFacts,
}

fn is_false(value: &bool) -> bool {
    !*value
}

static RECORDED: LazyLock<Vec<Recorded>> = LazyLock::new(|| {
    let table: Table = serde_json::from_str(RECORDED_TEXT).expect("the recorded facts parse");
    table.entries
});

thread_local! {
    /// Whether sources without a record get complete empty facts on this
    /// thread ([`unrecorded`]).
    static UNRECORDED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with sources without a record getting complete empty facts,
/// for a test that judges sources the plugin never read on purpose.
pub fn unrecorded<T>(f: impl FnOnce() -> T) -> T {
    let before = UNRECORDED.replace(true);
    let found = f();
    UNRECORDED.set(before);
    found
}

/// Whether the plugin reads the text of `path`.
fn is_read(path: &str) -> bool {
    !path.starts_with("patches/")
        && Path::new(path)
            .extension()
            .is_some_and(|extension| READ.iter().any(|read| extension == *read))
}

/// What to record for the sources `sources` of the unit `unit`, with its
/// Rust roots, bindgen types and kernel types, whether it is the runtime
/// provider (`provider`) and the crates of the runtime (`crates`).
fn wanted(
    sources: &BTreeMap<String, String>,
    unit: &ScanUnit,
    provider: bool,
    crates: &[String],
) -> String {
    let wanted = Recorded {
        sources: sources.clone(),
        roots: unit.rust_roots.clone(),
        crates: crates.to_vec(),
        bindgen: unit.bindgen_types.clone(),
        kernel: unit.kernel_types.clone(),
        provider,
        facts: ScanFacts::default(),
    };
    serde_json::to_string_pretty(&wanted).expect("a request serializes")
}

/// Writes the request `text` for the recorder to the directory `dir`.
fn request(dir: &std::ffi::OsStr, text: &str) {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("the request directory can be created");
    std::fs::write(dir.join(format!("{:016x}.json", hasher.finish())), text)
        .expect("the request can be written");
}

/// The facts of the unit `unit` whose files `files` (path and text) the
/// plugin read, the runtime provider when `provider`, in a scan of the
/// runtime crates `crates`: the recorded facts of the kinds core takes
/// from the plugin over complete empty facts.
pub fn unit_facts(
    unit: &ScanUnit,
    files: &[(String, String)],
    provider: bool,
    crates: &[String],
) -> ScanFacts {
    let empty = scan_facts::empty_facts(unit);
    let sources: BTreeMap<String, String> = files
        .iter()
        .filter(|(path, _)| is_read(path))
        .cloned()
        .collect();
    let found = RECORDED.iter().find(|recorded| {
        recorded.sources == sources
            && recorded.roots == unit.rust_roots
            && recorded.bindgen == unit.bindgen_types
            && recorded.kernel == unit.kernel_types
            && recorded.provider == provider
            && recorded.crates == crates
    });
    let dir = std::env::var_os(RECORD_ENV);
    if let (Some(dir), Some(_)) = (&dir, found) {
        request(dir, &wanted(&sources, unit, provider, crates));
    }
    let Some(found) = found else {
        if sources.is_empty() || UNRECORDED.get() {
            return empty;
        }
        let text = wanted(&sources, unit, provider, crates);
        if let Some(dir) = dir {
            request(&dir, &text);
            return empty;
        }
        panic!(
            "no recorded plugin answer for these sources; record it (scripts/record-scan-answers.py), or wrap a test that means to judge unread sources in recorded::unrecorded:\n{text}"
        );
    };
    let found = found.facts.clone();
    ScanFacts {
        native_exports: found.native_exports,
        header_refs: found.header_refs,
        c_data_sites: found.c_data_sites,
        imports: found.imports,
        provider_index: found.provider_index,
        bindgen_uses: found.bindgen_uses,
        kernel_type_roots: found.kernel_type_roots,
        modules: found.modules,
        params: found.params,
        crates: found.crates,
        glue: found.glue,
        hook_sites: found.hook_sites,
        abi: found.abi,
        path_attrs: found.path_attrs,
        trace_decls: found.trace_decls,
        facade_uses: found.facade_uses,
        facade_table: found.facade_table,
        ..empty
    }
}

/// The facts of the scan unit `unit`, read from its real directory, the
/// runtime provider when `provider`, in a scan of the runtime crates
/// `crates`.
pub fn of_unit(unit: &ScanUnit, provider: bool, crates: &[String]) -> ScanFacts {
    let real = Path::new(&unit.real);
    let files: Vec<(String, String)> = unit
        .files
        .iter()
        .filter(|path| !unit.unread.contains(path) && is_read(path))
        .map(|path| {
            let bytes = std::fs::read(real.join(path)).expect("the copy can be read");
            (path.clone(), String::from_utf8_lossy(&bytes).into_owned())
        })
        .collect();
    unit_facts(unit, &files, provider, crates)
}
