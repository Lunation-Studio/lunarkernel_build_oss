// SPDX-License-Identifier: Apache-2.0
//! The vendor plugin that the Rust runtime names (`plugin` of the
//! provider's `[provides] rust_runtime`), checked once for a build or a
//! check command; it answers the `scan` stage ([`super::scan`]) and the
//! `generate` stage ([`ProviderPlugin::run_generate`]).
//!
//! [`ProviderPlugin::new`] checks, in this order and before anything runs
//! or is remembered, that the build may use the plugin: the runtime is
//! declared and valid; no project plugin has its name; it could be
//! extracted (or, from a working tree, read); it is declared by the
//! provider's vendor; lunar.lock locks it as declared, hooks and gates
//! included; it answers `scan`, `generate` and `inspect`, with valid scan
//! and inspect gates and an `[inspect]` table; the
//! host can sandbox; and its entry is ready (a Rust plugin is built
//! offline, so it was fetched, even when its binary is already built). The
//! plugin's identity, the content key of its directory, is taken there
//! once: the scan memo and the build record use it, and a run refuses a
//! plugin that changed since.
//!
//! A generate run hands the plugin no file and is never remembered: the
//! context holds every request, and lunar checks and writes the answer
//! ([`crate::build::generate`]).

use anyhow::Result;
use lunar_plugin_api::Stage;
use lunar_plugin_api::generate::{
    GENERATE_RESULT_LIMIT, GENERATE_TIMEOUT, GenerateContext, GenerateResult,
};
use lunar_plugin_api::inspect::{
    INSPECT_INPUT_DIR, INSPECT_RESULT_LIMIT, INSPECT_TIMEOUT, InspectContext, InspectResult,
};
use lunar_plugin_api::scan::ScanRuntime;

use crate::build::index::VendorIndex;
use crate::build::problem::codes;
use crate::build::rust_runtime::{self, Runtime};
use crate::config::Project;
use crate::infra::error::ConfigError;
use crate::infra::home::Home;
use crate::infra::report::display_text;

use super::gates::Gate;
use super::hook::{HookPlugin, HookPlugins, SANDBOX_PLUGIN_DIR, SANDBOX_RUN_DIR, hook_failed};
use super::inspect::{InspectRun, InspectSource};
use super::inspect_input::InspectInput;
use super::inspect_table::InspectTable;
use super::sandbox::{self, Bwrap};
use super::scan::{ScanOrigin, ScanSetup};
use super::{Origin, Permission, Plugin, ResolvedEntry, v2};

/// The validated provider plugin for one build.
pub struct ProviderPlugin {
    pub(super) home: Home,
    hooked: HookPlugin,
    pub(super) gates: Vec<Gate>,
    /// Its inspect gates, in the order of its lock row.
    pub(super) inspect_gates: Vec<Gate>,
    /// `[inspect]` of its lock row (of its plugin.toml for a working tree).
    pub(super) inspect: InspectTable,
    pub(super) runtime: ScanRuntime,
    pub(super) origin: ScanOrigin,
    pub(super) bwrap: Bwrap,
    pub(super) entry: ResolvedEntry,
    /// The content key of the plugin directory when the entry was resolved.
    pub(super) identity: String,
    /// Kept for the extraction scratch directory the plugin runs from.
    _plugins: HookPlugins,
}

/// The inspect gates lunar judges, as a message lists them.
fn judged_gates() -> String {
    let gates: Vec<String> = crate::build::inspect::GATES
        .iter()
        .map(|(id, units)| format!("{id} ({units})"))
        .collect();
    format!(
        "the plugin of the Rust runtime answers exactly the inspect gates {}",
        gates.join(", ")
    )
}

/// The `E-PROV` error `message`.
fn provenance(message: String) -> ConfigError {
    ConfigError::new(format!("{} {message}", codes::E_PROV))
}

impl ProviderPlugin {
    /// The provider's plugin of a build of `project` from `index`, checked
    /// in the order of the module documentation.
    pub fn new(project: &Project, index: &VendorIndex, setup: ScanSetup) -> Result<ProviderPlugin> {
        let runtime = runtime_of(index)?;
        let own = super::own_plugins(project)?;
        no_own_plugin(&runtime, &own)?;
        let plugins = HookPlugins::load(project, &setup.home, index)?;
        ProviderPlugin::with_plugins(setup, runtime, &own, plugins)
    }

    /// [`ProviderPlugin::new`] from step 2 on, with the project's own
    /// plugins `own` and the plugins with hooks `plugins` already found.
    pub fn with_plugins(
        setup: ScanSetup,
        runtime: Runtime,
        own: &[Plugin],
        plugins: HookPlugins,
    ) -> Result<ProviderPlugin> {
        let name = runtime.plugin().to_string();
        // 2. A project plugin never stands in for the scan plugin.
        if let Some(shadowed) = plugins.shadowed.iter().find(|s| s.name == name) {
            return Err(ConfigError::new(format!(
                "the project's plugin {name} at {} has the name of plugin {name} of {} ({}), which answers scan for the Rust runtime; a project plugin never stands in for it",
                shadowed.by.display(),
                shadowed.from,
                shadowed.path
            ))
            .with_hint("rename the project's plugin (its directory and name in plugin.toml)")
            .into());
        }
        no_own_plugin(&runtime, own)?;
        // 3. It could not be extracted, or a declared plugin of the working
        // tree cannot be read.
        if let Some(broken) = plugins.broken.iter().find(|b| b.name == name) {
            return Err(super::vendor::not_extracted(broken).into());
        }
        let found = plugins.plugins.iter().find(|p| p.plugin.name == name);
        let Some(hooked) = found else {
            if let Some(err) = plugins.unusable() {
                return Err(err);
            }
            // 4. Not a plugin with hooks of the provider's vendor.
            return Err(provenance(format!(
                "{} provides rust_runtime with plugin {name}, but vendor {} declares no plugin {name} with hooks that this build loads",
                runtime.feature, runtime.vendor
            ))
            .with_hint(format!(
                "declare the plugin in `plugins` of vendor {}'s vendor.toml, with hooks = [\"scan\", \"generate\", \"inspect\"]",
                runtime.vendor
            ))
            .with_next("lunar plugin list")
            .into());
        };
        let plugin = &hooked.plugin;
        match &plugin.origin {
            Origin::Vendor { owner, .. } if *owner == runtime.vendor => {}
            _ => {
                return Err(provenance(format!(
                    "{} provides rust_runtime with plugin {name}, but {} is not declared by vendor {}",
                    runtime.feature,
                    super::hook::subject(plugin),
                    runtime.vendor
                ))
                .into());
            }
        }
        // 5. Locked as declared, hooks and gates included; within the trust
        // level when read from a working tree.
        if let Some(problem) = &hooked.problem {
            return Err(super::vendor::not_locked(plugin, problem).into());
        }
        // 6. It answers scan, generate and inspect, with valid gates and
        // markers.
        let subject = super::hook::subject(plugin);
        for stage in [Stage::Scan, Stage::Generate, Stage::Inspect] {
            if !plugin.manifest.hooks.contains(&stage) {
                return Err(provenance(format!(
                    "{subject} is the plugin of the Rust runtime, but its hooks do not list {stage}"
                ))
                .into());
            }
        }
        if let Some(problem) = super::gates::manifest_problems(&plugin.manifest)
            .into_iter()
            .chain(super::inspect_table::manifest_problems(&plugin.manifest))
            .next()
        {
            return Err(provenance(format!("{subject}: {problem}")).into());
        }
        let gates = plugin
            .manifest
            .gates
            .as_ref()
            .map(|g| g.of(Stage::Scan).to_vec())
            .unwrap_or_default();
        if gates.is_empty() {
            return Err(provenance(format!(
                "{subject} answers scan, but its [gates] declare no scan gate"
            ))
            .into());
        }
        let inspect_gates = plugin
            .manifest
            .gates
            .as_ref()
            .map(|g| g.of(Stage::Inspect).to_vec())
            .unwrap_or_default();
        if inspect_gates.is_empty() {
            return Err(provenance(format!(
                "{subject} answers inspect, but its [gates] declare no inspect gate"
            ))
            .into());
        }
        // lunar judges a closed set of inspect gates: a gate it does not
        // know would go unjudged, one it misses would not be checked.
        if let Some(gate) = inspect_gates.iter().find(|g| {
            !crate::build::inspect::GATES
                .iter()
                .any(|(id, units)| g.id == *id && g.units == *units)
        }) {
            return Err(provenance(format!(
                "{subject} answers inspect gate {} for {} units, which lunar does not judge; {}",
                gate.id,
                gate.units,
                judged_gates()
            ))
            .into());
        }
        if let Some((id, units)) = crate::build::inspect::GATES
            .iter()
            .find(|(id, _)| !inspect_gates.iter().any(|g| g.id == *id))
        {
            return Err(provenance(format!(
                "{subject} answers inspect, but its [gates] declare no inspect gate {id} for {units} units; {}",
                judged_gates()
            ))
            .into());
        }
        let Some(inspect) = plugin.manifest.inspect.clone() else {
            return Err(provenance(format!(
                "{subject} answers inspect, but its plugin.toml has no [inspect]"
            ))
            .into());
        };
        // 7. The sandbox; hooks have no --no-sandbox.
        let probed = match setup.sandbox {
            Some(probed) => probed,
            None => sandbox::available(&setup.lunar_exe, false),
        };
        let bwrap = probed.map_err(|found| {
            sandbox::unavailable(&plugin.name, Permission::Sandbox.as_str(), &found, false)
        })?;
        // 8. The entry: a Rust plugin is built offline, in the sandbox, so
        // its dependencies must be fetched, a built binary or not. The
        // identity is the content the entry was resolved for.
        super::cargo::require_fetched(&setup.home, plugin)?;
        let identity = super::cargo::content_key(&plugin.dir)?;
        let entry = v2::entry(&setup.home, plugin, &bwrap, &setup.lunar_exe)?;
        changed_since(plugin, &identity, Stage::Scan)?;
        Ok(ProviderPlugin {
            home: setup.home,
            hooked: hooked.clone(),
            gates,
            inspect_gates,
            inspect,
            runtime: runtime.scan_runtime(),
            origin: ScanOrigin::of(plugin),
            bwrap,
            entry,
            identity,
            _plugins: plugins,
        })
    }

    /// The content key of the plugin's directory that lunar checked.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The plugin that answers.
    pub fn plugin(&self) -> &Plugin {
        &self.hooked.plugin
    }

    /// Its scan gates, in the order of its lock row.
    pub fn gates(&self) -> &[Gate] {
        &self.gates
    }

    /// Its inspect gates, in the order of its lock row.
    pub fn inspect_gates(&self) -> &[Gate] {
        &self.inspect_gates
    }

    /// `[inspect]` of its lock row.
    pub fn inspect_table(&self) -> &InspectTable {
        &self.inspect
    }

    pub fn origin(&self) -> &ScanOrigin {
        &self.origin
    }

    /// What setup checked must still hold, also for a plugin kept between
    /// runs: the dependencies stay fetched (a memo hit or the binary built
    /// earlier does not stand in for them) and the directory is the one
    /// checked.
    pub(super) fn still_checked(&self, stage: Stage) -> Result<()> {
        super::cargo::require_fetched(&self.home, self.plugin())?;
        self.unchanged(stage)
    }

    /// That the plugin's directory is still the one lunar checked.
    pub(super) fn unchanged(&self, stage: Stage) -> Result<()> {
        changed_since(self.plugin(), &self.identity, stage)
    }

    /// The `plugin.hook_failed` error of a generate answer that breaks the
    /// rules.
    pub fn generate_failed(&self, why: &str) -> anyhow::Error {
        hook_failed(self.plugin(), Stage::Generate, why)
    }

    /// Runs the plugin's generate stage on `context` once, with no input
    /// and no memo, and parses its answer; lunar checks the answer before
    /// it writes anything ([`crate::build::generate`]). `plugin` and `run`
    /// of the context are filled in here.
    pub fn run_generate(&self, mut context: GenerateContext) -> Result<GenerateResult> {
        let plugin = self.plugin();
        self.still_checked(Stage::Generate)?;
        context.stage = Stage::Generate;
        context.plugin = lunar_plugin_api::HookPlugin {
            name: plugin.name.clone(),
            version: plugin.manifest.version.clone(),
            dir: SANDBOX_PLUGIN_DIR.into(),
            vendor: match &plugin.origin {
                Origin::Vendor { owner, .. } => Some(owner.clone()),
                Origin::Project | Origin::Global { .. } => None,
            },
        };
        context.run = lunar_plugin_api::HookRun {
            dir: SANDBOX_RUN_DIR.into(),
        };
        let run = v2::RunDir::new(&self.home, "generate", &plugin.name)?;
        let bytes = serde_json::to_vec(&context)?;
        #[cfg(test)]
        tests::before_generate();
        let failed = |why: &str| self.generate_failed(why);
        let result = v2::Execution {
            home: &self.home,
            plugin,
            bwrap: &self.bwrap,
            entry: &self.entry,
            run: &run,
            context: &bytes,
            inputs: &[],
            sources: &[],
            timeout: plugin.manifest.timeout.unwrap_or(GENERATE_TIMEOUT),
            result_limit: GENERATE_RESULT_LIMIT,
        }
        .execute(
            |bytes| {
                serde_json::from_slice::<GenerateResult>(bytes).map_err(|error| {
                    // A field name in the error is the plugin's text.
                    format!(
                        "result.json is not a generate result: {}",
                        display_text(&error.to_string())
                    )
                })
            },
            failed,
        )?;
        // A change while the plugin ran means that what ran may not be
        // what lunar checked.
        self.unchanged(Stage::Generate)?;
        Ok(result)
    }
}

impl ProviderPlugin {
    /// The `plugin.hook_failed` error of an inspect answer that breaks the
    /// rules.
    pub fn inspect_failed(&self, why: &str) -> anyhow::Error {
        hook_failed(self.plugin(), Stage::Inspect, why)
    }

    /// The hook context fields of the plugin.
    fn hook_plugin(&self) -> lunar_plugin_api::HookPlugin {
        let plugin = self.plugin();
        lunar_plugin_api::HookPlugin {
            name: plugin.name.clone(),
            version: plugin.manifest.version.clone(),
            dir: SANDBOX_PLUGIN_DIR.into(),
            vendor: match &plugin.origin {
                Origin::Vendor { owner, .. } => Some(owner.clone()),
                Origin::Project | Origin::Global { .. } => None,
            },
        }
    }

    /// A new inspect run: a private run directory, with the input
    /// directory `in/` next to it that lunar copies the objects into.
    pub fn prepare_inspect(&self) -> Result<InspectRun> {
        let run = v2::RunDir::new(&self.home, "inspect", &self.plugin().name)?;
        let input = InspectInput::create(&run.parent.join("in"))?;
        Ok(InspectRun {
            input,
            run: Some(run),
        })
    }

    /// Runs the plugin's inspect stage on `context` and the input of `run`
    /// once, never remembered, and parses its answer; lunar reconciles it
    /// before it judges anything ([`super::inspect::reconcile`]). `stage`,
    /// `plugin`, `run` and `runtime` of the context are filled in here.
    pub fn run_inspect(
        &self,
        mut context: InspectContext,
        run: InspectRun,
    ) -> Result<InspectResult> {
        let plugin = self.plugin();
        self.still_checked(Stage::Inspect)?;
        context.stage = Stage::Inspect;
        context.plugin = self.hook_plugin();
        context.run = lunar_plugin_api::HookRun {
            dir: SANDBOX_RUN_DIR.into(),
        };
        context.runtime = self.runtime.clone();
        let Some(dir) = run.run.as_ref() else {
            anyhow::bail!(
                "an inspect run of plugin {} has no run directory",
                plugin.name
            );
        };
        let bytes = serde_json::to_vec(&context)?;
        let sources = [(
            run.input.dir().to_path_buf(),
            std::path::PathBuf::from(INSPECT_INPUT_DIR),
        )];
        let failed = |why: &str| self.inspect_failed(why);
        let result = v2::Execution {
            home: &self.home,
            plugin,
            bwrap: &self.bwrap,
            entry: &self.entry,
            run: dir,
            context: &bytes,
            inputs: &[],
            sources: &sources,
            timeout: plugin.manifest.timeout.unwrap_or(INSPECT_TIMEOUT),
            result_limit: INSPECT_RESULT_LIMIT,
        }
        .execute(
            |bytes| {
                serde_json::from_slice::<InspectResult>(bytes).map_err(|error| {
                    // A field name in the error is the plugin's text.
                    format!(
                        "result.json is not an inspect result: {}",
                        display_text(&error.to_string())
                    )
                })
            },
            failed,
        )?;
        // A change while the plugin ran means that what ran may not be
        // what lunar checked.
        self.unchanged(Stage::Inspect)?;
        Ok(result)
    }
}

impl InspectSource for ProviderPlugin {
    fn inspect_gates(&self) -> &[Gate] {
        &self.inspect_gates
    }

    fn table(&self) -> &InspectTable {
        &self.inspect
    }

    fn prepare(&self) -> Result<InspectRun> {
        self.prepare_inspect()
    }

    fn inspect(&self, context: InspectContext, run: InspectRun) -> Result<InspectResult> {
        self.run_inspect(context, run)
    }

    fn failed(&self, why: &str) -> anyhow::Error {
        self.inspect_failed(why)
    }
}

/// That the directory of `plugin` still has the content key `identity`;
/// a plugin that changed after lunar checked it does not run.
fn changed_since(plugin: &Plugin, identity: &str, stage: Stage) -> Result<()> {
    let now = super::cargo::content_key(&plugin.dir)?;
    if now != identity {
        return Err(hook_failed(
            plugin,
            stage,
            format!(
                "its directory {} changed after lunar checked it (content key {identity}, now {now}); lunar runs only the plugin it checked, so run the command again",
                plugin.dir.display()
            ),
        ));
    }
    Ok(())
}

/// Step 1: the runtime of `index`; none is `E-PROV`, and one that a
/// repository other than lunar's provides is `vendor.not_supported`.
pub(super) fn runtime_of(index: &VendorIndex) -> Result<Runtime> {
    let runtime = rust_runtime::of(index)?.ok_or_else(|| {
        provenance(
            "no feature provides rust_runtime, so no plugin may read the Rust sources of the vendor tree".to_string(),
        )
        .with_hint("declare [provides] rust_runtime in the manifest.toml of the feature that provides the Rust runtime (docs/en/reference/features.md)")
    })?;
    rust_runtime::from_lunar(index, &runtime)?;
    Ok(runtime)
}

/// Step 2 for a project plugin that the vendor does not declare under the
/// same directory name: a project plugin has the runtime plugin's name.
fn no_own_plugin(runtime: &Runtime, own: &[Plugin]) -> Result<()> {
    if let Some(plugin) = own.iter().find(|p| p.name == runtime.plugin()) {
        return Err(ConfigError::new(format!(
            "the project's plugin {} at {} has the name of the plugin that [provides] rust_runtime of {} names, which answers scan for the Rust runtime; a project plugin never stands in for it",
            plugin.name,
            plugin.dir.display(),
            runtime.feature
        ))
        .with_hint("rename the project's plugin (its directory and name in plugin.toml)")
        .into());
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    thread_local! {
        /// How many times this thread ran a generate plugin.
        pub(crate) static GENERATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Counts a generate run.
    pub(super) fn before_generate() {
        GENERATED.with(|n| n.set(n.get() + 1));
    }
}
