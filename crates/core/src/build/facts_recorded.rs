// SPDX-License-Identifier: Apache-2.0
//! Source facts that the plugin answered for the sources of the unit
//! tests (`tests/support/recorded.rs`): the tests of what core judges and
//! generates from the facts take them from here, by the sources they
//! write.

use std::collections::BTreeMap;
use std::path::Path;

use lunar_plugin_api::scan::{GlueScans, RustCrates, ScanUnit};

use super::FeatureFacts;
use crate::build::manifest::BuildSpec;
use crate::plugin::scan_facts::{bindgen_types, kernel_types, rust_roots, unit_spec};

mod shared {
    use crate as lunar_core;

    include!("../../tests/support/recorded.rs");
}

pub(crate) use shared::{CRATES, of_unit, unrecorded};

/// The facts of a feature with the files `files` (path and text), the
/// build description `spec`, the bindgen types `bindgen` and the kernel
/// types `kernel` of its golden, as the plugin read them.
fn of_files(
    files: &[(String, String)],
    spec: Option<&BuildSpec>,
    bindgen: Vec<String>,
    kernel: Vec<String>,
) -> FeatureFacts {
    let unit = ScanUnit {
        id: "recorded".into(),
        files: files.iter().map(|(path, _)| path.clone()).collect(),
        rust_roots: spec.map(rust_roots).unwrap_or_default(),
        bindgen_types: bindgen,
        kernel_types: kernel,
        ..ScanUnit::default()
    };
    let crates = CRATES.map(str::to_string);
    let found = shared::unit_facts(&unit, files, false, &crates);
    FeatureFacts {
        runtime_crate: Some(CRATES[0].to_string()),
        ..FeatureFacts::of_answer(&found, &BTreeMap::new())
    }
}

/// The facts of a feature with the files `files` (path and text) and the
/// build description `spec`, as the plugin read them.
pub(crate) fn facts(files: &[(&str, &str)], spec: Option<&BuildSpec>) -> FeatureFacts {
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(path, text)| ((*path).to_string(), (*text).to_string()))
        .collect();
    of_files(&files, spec, Vec::new(), Vec::new())
}

/// The crates and glue facts of a feature with the files `files` (path and
/// text) and the build description `spec`.
pub(crate) fn glue(files: &[(&str, &str)], spec: &BuildSpec) -> (RustCrates, GlueScans) {
    let facts = facts(files, Some(spec));
    let crates = facts.crates.expect("the crate facts are complete");
    let glue = facts.glue.expect("the glue facts are complete");
    (crates, glue)
}

/// The files of the feature in `dir` with their text, sorted by path; a
/// file that is not UTF-8 is read lossily.
pub(crate) fn files_of(dir: &Path) -> Vec<(String, String)> {
    let mut paths = Vec::new();
    crate::build::manifest::walk_files(dir, "", &mut paths).expect("the feature can be listed");
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(dir.join(&path)).expect("the file can be read");
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (path, text)
        })
        .collect()
}

/// The bytes of the kernel types golden of the feature in `dir`; `None`
/// without one.
fn golden_of(dir: &Path) -> Option<Vec<u8>> {
    std::fs::read(dir.join(crate::kmi::kernel_types::FILE)).ok()
}

/// The facts of the feature in `dir` with the build description `spec`, as
/// the plugin read them.
pub(crate) fn of_dir_with(dir: &Path, spec: &BuildSpec) -> FeatureFacts {
    let files = files_of(dir);
    let golden = golden_of(dir);
    let bindgen = bindgen_types(dir, spec, golden.as_deref());
    of_files(&files, Some(spec), bindgen, kernel_types(golden.as_deref()))
}

/// The facts of the feature in `dir`, as the plugin read them.
pub(crate) fn of_dir(dir: &Path) -> FeatureFacts {
    let files = files_of(dir);
    let paths: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
    let id = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = std::fs::read_to_string(dir.join(crate::build::index::BUILD_FILE)).ok();
    let spec = unit_spec(&id, &paths, text.as_deref());
    let golden = golden_of(dir);
    let bindgen = spec
        .as_ref()
        .map(|spec| bindgen_types(dir, spec, golden.as_deref()))
        .unwrap_or_default();
    of_files(
        &files,
        spec.as_ref(),
        bindgen,
        kernel_types(golden.as_deref()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sources that the plugin never answered for.
    const NEVER_RECORDED: &str = "// SPDX-License-Identifier: GPL-2.0\nfn never_recorded() {}\n";

    #[test]
    fn the_runtime_crates_the_plugin_was_told_key_the_recorded_answer() {
        let files = [(
            "main.rs".to_string(),
            "use lunar_core::stats;\nuse lunar::ctx;\n".to_string(),
        )];
        let unit = ScanUnit {
            id: "recorded".into(),
            files: vec!["main.rs".to_string()],
            ..ScanUnit::default()
        };
        let crates_of = |crates: &[&str]| -> Vec<String> {
            let crates: Vec<String> = crates.iter().map(|c| c.to_string()).collect();
            let found = shared::unit_facts(&unit, &files, false, &crates);
            let Some(lunar_plugin_api::scan::Fact::Complete { value }) = found.facade_uses else {
                panic!("no complete facade uses");
            };
            value
                .files
                .iter()
                .flat_map(|file| &file.uses)
                .map(|found| format!("{}::{}", found.krate, found.item))
                .collect()
        };
        assert_eq!(crates_of(&CRATES), ["lunar_core::stats", "lunar::ctx"]);
        assert_eq!(crates_of(&["lunar"]), ["lunar::ctx"]);
    }

    #[test]
    fn sources_without_a_record_fail_unless_the_test_opts_in() {
        let files = [("main.rs", NEVER_RECORDED)];
        // A run that records the requests gives empty facts meanwhile.
        if std::env::var_os("LUNAR_RECORD_FACTS").is_none() {
            let missed = std::panic::catch_unwind(|| facts(&files, None));
            assert!(missed.is_err(), "a source without a record was judged");
        }
        let empty = unrecorded(|| facts(&files, None));
        let imports = empty.imports.expect("the import facts are complete");
        let paths: Vec<&str> = imports.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["main.rs"]);
        assert!(imports.files[0].imports.is_empty());
    }
}
