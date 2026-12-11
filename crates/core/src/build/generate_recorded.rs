// SPDX-License-Identifier: Apache-2.0
//! The plugin's recorded answers at the generate stage
//! (`tests/support/recorded_generate.rs`), for the tests that stage
//! generated sources: a request is answered as the plugin answered it when
//! it was recorded, and staging checks and writes the answer as a build
//! does.

use std::path::{Path, PathBuf};

use anyhow::Result;
use lunar_plugin_api::generate::{
    FeatureRequest, GENERATE_SCHEMA_VERSION, GenerateContext, GenerateMode, GenerateObject,
    GenerateRequest, GenerateResult, GenerateUnit, GenerateUnitResult,
};
use lunar_plugin_api::{HookPlugin, HookRun, ScanRuntime, Stage};

use crate::build::generate::{self, FeatureUnit, GenerateSource, Generator, Scope};
use crate::build::manifest::BuildSpec;
use crate::build::rust_runtime;
use crate::infra::generated::BUILD_MARKER;

mod shared {
    include!("../../tests/support/recorded_generate.rs");
}

/// The ID of the unit of a test.
pub(crate) const UNIT: &str = "tests/demo";

/// The context of one unit with `request`, as core would send it for the
/// tests' runtime.
pub(crate) fn context(mode: GenerateMode, request: GenerateRequest) -> GenerateContext {
    GenerateContext {
        schema_version: GENERATE_SCHEMA_VERSION,
        stage: Stage::Generate,
        plugin: HookPlugin {
            name: "lunar-rust".into(),
            version: "1.0.0".into(),
            dir: PathBuf::from("/lunar/plugin"),
            vendor: Some("lunar".into()),
        },
        run: HookRun {
            dir: PathBuf::from("/lunar/run"),
        },
        runtime: ScanRuntime {
            feature: "rust/lunar".into(),
            crates: crate::build::facts::recorded::CRATES
                .map(str::to_string)
                .to_vec(),
        },
        marker: BUILD_MARKER.into(),
        mode,
        units: vec![GenerateUnit {
            id: UNIT.into(),
            vendor: "lunar".into(),
            request,
        }],
    }
}

/// The plugin's recorded answer for `request`, which must not be a
/// failure.
pub(crate) fn answer(mode: GenerateMode, request: GenerateRequest) -> GenerateUnitResult {
    let context = context(mode, request);
    let found = shared::generate_answer(&context, &context.units[0]);
    assert_eq!(found.id, UNIT);
    assert!(found.failure.is_none(), "{:?}", found.failure);
    found
}

/// The objects of `spec` with their sources, as a feature request names
/// them.
pub(crate) fn objects_of(spec: &BuildSpec) -> Vec<GenerateObject> {
    spec.object
        .iter()
        .map(|object| GenerateObject {
            name: object.get_ref().name.clone(),
            sources: object.get_ref().sources.clone(),
        })
        .collect()
}

/// The plugin as it answered when its answers were recorded.
pub(crate) struct Recorded;

impl GenerateSource for Recorded {
    fn generate(&self, context: GenerateContext) -> Result<GenerateResult> {
        Ok(GenerateResult {
            schema_version: GENERATE_SCHEMA_VERSION,
            units: context
                .units
                .iter()
                .map(|unit| shared::generate_answer(&context, unit))
                .collect(),
        })
    }
}

/// Stages what `request` asks for in the feature [`UNIT`] staged in `dir`
/// with the build description `build`, as a build does: the recorded
/// plugin answers, staging checks the answer and writes it to `dir` and
/// `build`. A request for nothing writes nothing.
pub(crate) fn render(
    dir: &Path,
    build: &mut BuildSpec,
    mode: GenerateMode,
    request: FeatureRequest,
) -> Result<()> {
    if generate::is_empty(&request) {
        return Ok(());
    }
    let runtime = rust_runtime::lunar();
    let generator = Generator {
        runtime: Some(&runtime),
        scope: Scope::All("lunar"),
        source: Some(&Recorded),
    };
    let staged = build.clone();
    let units = [FeatureUnit {
        id: UNIT,
        dir,
        spec: &staged,
        request,
    }];
    let answers = generate::generate(&generator, mode, &units, None)?;
    generate::write_feature(dir, build, &answers.features[0])?;
    Ok(())
}
