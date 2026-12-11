// SPDX-License-Identifier: Apache-2.0
//! Support of the integration tests that judge Rust sources: the source
//! facts the plugin answered for them, from the recorded table.

#![allow(dead_code, reason = "each test crate uses only some of the helpers")]

pub mod recorded;
pub mod recorded_generate;

use std::collections::BTreeMap;
use std::path::Path;

use lunar_core::build::facts::{FactState, FeatureFacts};
use lunar_core::build::index::{BUILD_FILE, IndexedFeature, VendorIndex};
use lunar_core::plugin::scan_facts;
use lunar_plugin_api::scan::ScanUnit;

/// The facts of `feature`, whose files are below `dir`, as the plugin
/// read them; `provider` when it is the runtime provider, `crates` the
/// crates of the runtime.
fn facts_of(
    dir: &Path,
    feature: &IndexedFeature,
    provider: bool,
    crates: &[String],
) -> FeatureFacts {
    let spec = scan_facts::unit_spec(
        &feature.id,
        &feature.paths,
        feature.texts.get(BUILD_FILE).map(String::as_str),
    );
    let golden = std::fs::read(dir.join(lunar_core::kmi::kernel_types::FILE)).ok();
    let unit = ScanUnit {
        id: feature.id.clone(),
        files: feature.paths.clone(),
        rust_roots: spec
            .as_ref()
            .map(scan_facts::rust_roots)
            .unwrap_or_default(),
        bindgen_types: spec
            .as_ref()
            .map(|spec| scan_facts::bindgen_types(dir, spec, golden.as_deref()))
            .unwrap_or_default(),
        kernel_types: scan_facts::kernel_types(golden.as_deref()),
        ..ScanUnit::default()
    };
    let files: Vec<(String, String)> = feature
        .paths
        .iter()
        .filter_map(|path| {
            let bytes = std::fs::read(dir.join(path)).ok()?;
            Some((path.clone(), String::from_utf8_lossy(&bytes).into_owned()))
        })
        .collect();
    let found = recorded::unit_facts(&unit, &files, provider, crates);
    FeatureFacts::of_answer(&found, &BTreeMap::new())
}

/// Gives every feature with sources of `index`, the vendor tree at
/// `root`, the facts the plugin answered for its sources.
pub fn attach(root: &Path, index: &mut VendorIndex) {
    let runtime = lunar_core::build::rust_runtime::of(index).ok().flatten();
    let crates = match &runtime {
        Some(runtime) => runtime.crates().to_vec(),
        None => recorded::CRATES.map(str::to_string).to_vec(),
    };
    let provider_id = runtime.map(|runtime| runtime.feature);
    for feature in index.features.values_mut() {
        if feature.facts == FactState::None {
            continue;
        }
        let provider = provider_id.as_deref() == Some(feature.id.as_str());
        let facts = facts_of(&root.join(&feature.id), feature, provider, &crates);
        feature.facts = FactState::ready(facts);
    }
}

/// The index of the vendor tree at `root` with the facts of [`attach`].
pub fn index(root: &Path) -> VendorIndex {
    let mut index = VendorIndex::from_dir(root).unwrap();
    attach(root, &mut index);
    index
}

/// The plugin's recorded answers at the generate stage
/// ([`recorded_generate`]), as a source of the generate stage.
pub struct RecordedGenerate;

impl lunar_core::build::generate::GenerateSource for RecordedGenerate {
    fn generate(
        &self,
        context: lunar_plugin_api::generate::GenerateContext,
    ) -> anyhow::Result<lunar_plugin_api::generate::GenerateResult> {
        Ok(lunar_plugin_api::generate::GenerateResult {
            schema_version: lunar_plugin_api::generate::GENERATE_SCHEMA_VERSION,
            units: context
                .units
                .iter()
                .map(|unit| recorded_generate::generate_answer(&context, unit))
                .collect(),
        })
    }
}
