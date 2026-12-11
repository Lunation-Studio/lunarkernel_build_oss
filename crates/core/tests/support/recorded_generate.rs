// SPDX-License-Identifier: Apache-2.0
// The answers that the plugin gave at the generate stage for the requests
// of the tests, recorded in the echo fixture's `recorded-generate.json` by
// `scripts/record-scan-answers.py`. The library's unit tests and the
// integration tests share this file.
//
// An answer belongs to one unit and to the context it was rendered in
// (the runtime, the marker and the staging mode); the plugin's process
// fields of the context are not part of it. A unit without a record
// fails the test, since an empty answer could make it pass for the wrong
// reason. With `LUNAR_RECORD_FACTS` set to a directory, every lookup is
// written there as `generate-<hash>.json`, with a record or without: the
// script records the units without one (which get an empty answer
// meanwhile), and `--prune` keeps the records that a run looked up.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::LazyLock;

use lunar_plugin_api::generate::{GenerateContext, GenerateUnit, GenerateUnitResult};
use serde::Deserialize;

/// The recorded answers.
const RECORDED_GENERATE_TEXT: &str =
    include_str!("../fixtures/scan-plugins/lunar-rust-echo/recorded-generate.json");

/// The directory that every lookup is written to.
const RECORD_GENERATE_ENV: &str = "LUNAR_RECORD_FACTS";

/// The prefix of the request files of the generate stage in that
/// directory.
pub const GENERATE_REQUEST_PREFIX: &str = "generate-";

/// The recorded table: the hash of the plugin sources that answered
/// (`scripts/record-scan-answers.py --check` compares it with a plugin
/// tree) and the answers.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateTable {
    /// Only the record script reads it.
    #[serde(rename = "plugin_source")]
    _plugin_source: String,
    entries: Vec<GenerateRecorded>,
}

/// What the plugin answered for one unit in a context.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateRecorded {
    /// The fields of the context that the answer depends on: `runtime`,
    /// `marker` and `mode`.
    context: serde_json::Value,
    unit: serde_json::Value,
    result: GenerateUnitResult,
}

static RECORDED_GENERATE: LazyLock<Vec<GenerateRecorded>> = LazyLock::new(|| {
    let table: GenerateTable =
        serde_json::from_str(RECORDED_GENERATE_TEXT).expect("the recorded answers parse");
    table.entries
});

/// The fields of `context` that a recorded answer is keyed by.
pub fn generate_key(context: &GenerateContext) -> serde_json::Value {
    serde_json::json!({
        "runtime": context.runtime,
        "marker": context.marker,
        "mode": context.mode,
    })
}

/// What the plugin answered for the unit `unit` of `context`, from the
/// recorded table.
pub fn generate_answer(context: &GenerateContext, unit: &GenerateUnit) -> GenerateUnitResult {
    let key = generate_key(context);
    let unit_value = serde_json::to_value(unit).expect("a unit serializes");
    let found = RECORDED_GENERATE
        .iter()
        .find(|recorded| recorded.context == key && recorded.unit == unit_value);
    let request = serde_json::json!({"context": key, "unit": unit_value});
    let text = serde_json::to_string_pretty(&request).expect("a request serializes");
    let dir = std::env::var_os(RECORD_GENERATE_ENV);
    if let Some(dir) = &dir {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let dir = Path::new(&dir);
        std::fs::create_dir_all(dir).expect("the request directory can be created");
        std::fs::write(
            dir.join(format!(
                "{GENERATE_REQUEST_PREFIX}{:016x}.json",
                hasher.finish()
            )),
            &text,
        )
        .expect("the request can be written");
    }
    if let Some(found) = found {
        return found.result.clone();
    }
    if dir.is_some() {
        return GenerateUnitResult {
            id: unit.id.clone(),
            ..GenerateUnitResult::default()
        };
    }
    panic!(
        "no recorded plugin answer for this generate request; record it (scripts/record-scan-answers.py):\n{text}"
    );
}
