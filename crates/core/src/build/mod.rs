// SPDX-License-Identifier: Apache-2.0
pub mod binding;
pub mod binds;
pub mod bless;
pub mod branch_vendor;
pub mod bzl;
pub mod capability;
pub mod check_all;
pub(crate) mod compose;
pub mod embed;
pub mod explain;
pub mod ext;
pub mod external;
pub mod facts;
pub mod feature;
pub mod generate;
#[cfg(test)]
pub(crate) mod generate_recorded;
pub mod index;
pub mod inspect;
pub mod kconfig;
pub mod levels;
pub mod manifest;
pub mod modgroup;
pub mod not_loaded;
mod off;
pub mod pins;
pub mod pipeline;
pub mod plan;
pub mod preflight;
pub mod problem;
mod profile_lint;
pub(crate) mod provenance;
pub mod relations;
pub mod release;
pub mod runtime;
pub mod rust_runtime;
pub mod show;
pub mod staged;
pub mod stock_symbols;
pub mod vendor;
pub mod vendor_change;
pub mod vendor_graph;
pub(crate) mod vendor_index;
pub mod vendor_manifest;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::build::capability::{Capability, ProviderRecord, Providers};
use crate::build::feature::{FeatureJob, FeatureRecord, IntegrationRecord, PatchRecord};
use crate::build::index::VendorIndex;
use crate::build::not_loaded::ModulesNotLoaded;
use crate::build::pipeline::{
    CcacheRecord, CcacheSetup, Env, Fragment, Job, KeyRecord, ModuleRecord, Phase, Retry,
};
use crate::build::problem::{Problem, codes, diagnostic_level};
use crate::build::runtime::RuntimeCheck;
use crate::build::vendor::{VendorInput, VendorRecord};
use crate::config::device::{ResolvedDevice, names_as_written};
use crate::config::lock::{Lock, LockedToolchain};
use crate::config::module_groups::{self, BuiltBy, FeatureContribution, ResolvedGroup};
use crate::config::{Ccache, FeatureMode, FeatureRef, Profile, Project, Repo, Source};
use crate::device::moduleset;
use crate::infra::error::{
    ConfigError, ErrorDetails, ErrorExt, ResultExt, invocation_or, location, lunar_command,
};
use crate::infra::git;
use crate::infra::home::Home;
use crate::infra::progress::{self, Verb};
use crate::infra::remote::Fetcher;
use crate::infra::runner::Runner;
use crate::infra::utc::UtcTime;
use crate::kmi::{self, KmiReport};
use crate::package::ak3;
use crate::package::{self, PackageRecord};
use crate::plugin::hook::{BuildHooks, HookInput};
use crate::source;
use crate::source::content;
use crate::source::fetch;
use crate::source::system_toolchain::{self, Origin, SystemToolchain, ToolchainRecord};
use crate::source::toolchain::{self, ComponentPlan};
use crate::source::version::{self, Date, ProductVersion, UnameRequest};
use lunar_plugin_api::Stage;

pub const BUILD_FILE: &str = "build.json";
const HASH_LENGTH: usize = 12;

pub struct BuildEnv<'a> {
    pub project: &'a Project,
    pub home: &'a Home,
    pub runner: &'a Runner,
    pub fetcher: &'a dyn Fetcher,
    /// Where the compilers come from (`--toolchain`).
    pub toolchain: Origin,
}

impl BuildEnv<'_> {
    fn pipeline(&self) -> Env<'_> {
        Env {
            home: self.home,
            runner: self.runner,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolchainSet {
    pub plans: Vec<ComponentPlan>,
    /// The lock entries of the planned components; with a system toolchain
    /// only what it was checked against.
    pub locked: Vec<LockedToolchain>,
    pub paths: Vec<(String, PathBuf)>,
    pub hash: String,
    /// The host's toolchain that stands in for the locked one
    /// (`--toolchain system`).
    pub system: Option<SystemToolchain>,
}

impl ToolchainSet {
    /// The toolchains `build.json` lists as used: none with a system
    /// toolchain, whose programs `toolchain.tools` lists instead.
    pub fn used(&self) -> Vec<LockedToolchain> {
        if self.system.is_some() {
            Vec::new()
        } else {
            self.locked.clone()
        }
    }

    pub fn record(&self) -> ToolchainRecord {
        self.system
            .as_ref()
            .map_or_else(ToolchainRecord::lock, SystemToolchain::record)
    }

    /// The clang the module groups are keyed and checked by: the locked one,
    /// or for a system toolchain the locked version (which the msm tree asks
    /// for and the system clang matched in major) with the system
    /// toolchain's hash in place of the commit, so cached msm trees are not
    /// shared with the prebuilt clang.
    pub fn group_clang(&self) -> Option<LockedToolchain> {
        let locked = self.locked.iter().find(|t| t.component == "clang")?;
        Some(match &self.system {
            Some(_) => LockedToolchain {
                commit: format!("system-{}", self.hash),
                ..locked.clone()
            },
            None => locked.clone(),
        })
    }
}

pub fn toolchain_hash(locked: &[LockedToolchain]) -> String {
    let mut sorted: Vec<&LockedToolchain> = locked.iter().collect();
    sorted.sort_by(|a, b| (&a.component, &a.subdir).cmp(&(&b.component, &b.subdir)));
    let mut hasher = Sha256::new();
    for entry in sorted {
        for field in [
            &entry.component,
            &entry.version,
            &entry.repo,
            &entry.reference,
            &entry.commit,
            &entry.subdir,
            &entry.content_sha256,
        ] {
            hasher.update(field.as_bytes());
            hasher.update(*b"\t");
        }
        hasher.update(b"\n");
    }
    content::hex(&hasher.finalize())[..HASH_LENGTH].to_string()
}

pub fn toolchain_set(
    project: &Project,
    home: &Home,
    source: &Source,
    origin: Origin,
    fetcher: &dyn Fetcher,
) -> Result<ToolchainSet> {
    let plans = toolchain::plan_components(&project.toolchains, source)?;
    let lock = Lock::load(&project.root)?;
    let locked: Vec<LockedToolchain> = plans
        .iter()
        .filter_map(|plan| {
            lock.toolchain(&plan.component, &plan.repo, &plan.reference, &plan.subdir)
                .cloned()
        })
        .collect();
    if origin == Origin::System {
        let system = system_toolchain_for(home, fetcher, &plans, &locked);
        system.require(&source.id)?;
        let paths = system.materialize(home)?;
        return Ok(ToolchainSet {
            plans,
            locked,
            paths,
            hash: system.hash(),
            system: Some(system),
        });
    }
    let paths = toolchain::installed_paths(home, &lock, &plans)?;
    let hash = toolchain_hash(&locked);
    Ok(ToolchainSet {
        plans,
        locked,
        paths,
        hash,
        system: None,
    })
}

/// Looks for the host's toolchain for a source whose planned components
/// have the lock entries `locked`, and checks it against them.
pub fn system_toolchain_for(
    home: &Home,
    fetcher: &dyn Fetcher,
    plans: &[ComponentPlan],
    locked: &[LockedToolchain],
) -> SystemToolchain {
    let clang = locked.iter().find(|t| t.component == "clang").map(|clang| {
        let llvm =
            system_toolchain::pinned_llvm(home, fetcher, clang).map_err(|err| format!("{err:#}"));
        (clang.clone(), llvm)
    });
    let system = system_toolchain::system_search_dirs();
    let host = crate::infra::runner::host_search_dirs();
    system_toolchain::probe(
        plans,
        &system_toolchain::Expected { clang },
        &system_toolchain::Search {
            system: &system,
            host: &host,
        },
    )
}

pub fn baseline_relative(tag: &str, hash: &str) -> PathBuf {
    Path::new("cache").join("baselines").join(tag).join(hash)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineState {
    Missing,
    Current,
    Stale,
}

/// Baselines are keyed by tag and toolchain only, so `make_vars` (which can
/// change CRCs and Rust symbol hashes) are compared against the recorded ones.
/// Baselines written before `make_vars` were recorded count as current.
pub fn baseline_state(dir: &Path, make_vars: &BTreeMap<String, String>) -> Result<BaselineState> {
    let path = dir.join(BUILD_FILE);
    if !path.is_file() {
        return Ok(BaselineState::Missing);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let record: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let Some(recorded) = record.get("make_vars") else {
        return Ok(BaselineState::Current);
    };
    let recorded: BTreeMap<String, String> = serde_json::from_value(recorded.clone())
        .with_context(|| format!("invalid make_vars in {}", path.display()))?;
    Ok(if &recorded == make_vars {
        BaselineState::Current
    } else {
        BaselineState::Stale
    })
}

pub fn dist_relative(build_id: &str) -> PathBuf {
    Path::new("dist").join(build_id)
}

pub fn ccache_setup(
    home: &Home,
    config: &Ccache,
    source: &Source,
    hash: &str,
) -> Result<Option<CcacheSetup>> {
    if !config.enabled {
        return Ok(None);
    }
    Ok(Some(CcacheSetup {
        dir: home.join(format!("cache/ccache/{}/{hash}", source.id))?,
        max_size: config.max_size.clone(),
    }))
}

pub fn kernel_version_from_makefile(text: &str) -> Option<String> {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    };
    let version = field("VERSION")?;
    let patch = field("PATCHLEVEL")?;
    let sub = field("SUBLEVEL")?;
    let numeric = [&version, &patch, &sub]
        .iter()
        .all(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()));
    numeric.then(|| format!("{version}.{patch}.{sub}"))
}

fn bare_repo(home: &Home, source: &Source) -> Result<PathBuf> {
    match &source.repo {
        Repo::Git { url, .. } => home.join(fetch::bare_repo_path(url)),
        other => Err(ConfigError::new(format!(
            "building sources of kind = \"{}\" is not supported yet (source {})",
            other.kind().as_str(),
            source.id
        ))
        .into()),
    }
}

fn git_show(home: &Home, bare: &Path, args: &[&str]) -> Result<String> {
    let tmp = home.tmp_dir()?;
    let bare = bare.to_string_lossy();
    let mut full = vec!["--git-dir", bare.as_ref()];
    full.extend_from_slice(args);
    git::run(&tmp, &full)
}

#[derive(Debug, Clone)]
pub struct ResolvedSource {
    pub tag: String,
    pub commit: String,
    pub epoch: i64,
}

pub fn ensure_source(env: &BuildEnv, source: &Source, tag: Option<&str>) -> Result<ResolvedSource> {
    let tag = fetch::resolve_tag(source, tag, env.fetcher)?;
    let mut lock = Lock::load(&env.project.root)?;
    let fetched = fetch::fetch_source(env.home, &mut lock, source, &tag)?;
    lock.save(&env.project.root)?;
    let bare = bare_repo(env.home, source)?;
    let epoch = git_show(
        env.home,
        &bare,
        &["show", "-s", "--format=%ct", &fetched.commit],
    )?
    .trim()
    .parse::<i64>()
    .context("cannot read the commit time of the source")?;
    Ok(ResolvedSource {
        tag,
        commit: fetched.commit,
        epoch,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct KmiSummary {
    pub passed: bool,
    pub failures: Vec<String>,
    pub official_mismatches: Option<usize>,
    pub official_compared: Option<usize>,
    pub official_missing: Option<usize>,
    pub official_overridden: Option<usize>,
    pub baseline_added: Option<usize>,
    pub modules_checked: usize,
    pub modules_failed: usize,
    pub report: String,
}

impl KmiSummary {
    pub fn of(report: &KmiReport) -> Self {
        Self {
            passed: report.passed,
            failures: report.failures.clone(),
            official_mismatches: report.official.as_ref().map(|o| o.mismatches.len()),
            official_compared: report.official.as_ref().map(|o| o.compared),
            official_missing: report.official.as_ref().map(|o| o.missing.len()),
            official_overridden: report.official.as_ref().map(|o| o.overridden.len()),
            baseline_added: report.baseline.as_ref().map(|b| b.added.len()),
            modules_checked: report.modules.len(),
            modules_failed: report.modules.iter().filter(|m| !m.passed()).count(),
            report: kmi::REPORT_FILE.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildRecord {
    /// The version of this format (docs/en/reference/build.md); raised when a
    /// field is renamed or changes meaning.
    pub schema_version: u32,
    pub build_id: String,
    pub kind: &'static str,
    pub profile: Option<String>,
    pub version: Option<String>,
    /// The product version of the build id and the package name; a channel
    /// build's `version` is its rendered template instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_version: Option<String>,
    pub source: String,
    pub tag: String,
    pub commit: String,
    pub kernel_release: String,
    pub uname_suffix: Option<String>,
    /// The release channel of a profile build; `None` for a build with a
    /// product version (`--version`) and for a baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<release::ChannelRecord>,
    pub runner: String,
    pub image_reference: Option<String>,
    pub jobs_requested: u32,
    pub jobs_used: u32,
    pub retries: Vec<Retry>,
    pub toolchain_hash: String,
    pub toolchains: Vec<LockedToolchain>,
    /// Where the compilers came from: `origin = "lock"`, or `"system"` with
    /// the programs and the pinned versions they matched.
    pub toolchain: ToolchainRecord,
    pub make_vars: BTreeMap<String, String>,
    pub phases: Vec<Phase>,
    pub total_seconds: f64,
    pub peak_rss_kb: Option<u64>,
    pub cgroup_peak_bytes: Option<u64>,
    pub ccache: Option<CcacheRecord>,
    pub image_sha256: String,
    pub image_bytes: u64,
    pub symvers: String,
    pub symvers_fallback: bool,
    pub deleted_files: Vec<String>,
    pub extra_files: Vec<String>,
    /// One row for each repository with features in the build's index,
    /// lunar's first; none for a build that staged no vendor.
    pub vendors: Vec<vendor::RepoRecord>,
    pub features: Vec<FeatureRecord>,
    pub integration: Option<IntegrationRecord>,
    pub patches: Vec<PatchRecord>,
    pub modules: Vec<ModuleRecord>,
    /// What the build expects of the kernel it makes, from the configure
    /// hooks of plugins.
    pub expect: BuildExpect,
    /// By plugin name, the `record` of each hook stage that gave one, by
    /// stage (`configure`, `embed`), and `log`, the sha256 of its embed
    /// round-2 log.
    pub plugins: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// What the board layers and the features' `params` add to the stock
    /// kernel command line, as written to `cmdline.txt`; absent when they
    /// add nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    pub capabilities: Providers,
    pub runtime_checks: Vec<RuntimeCheck>,
    /// The names of the unsafe keys the profile turns on.
    #[serde(rename = "unsafe")]
    pub unsafe_options: Vec<String>,
    /// What those keys do to the kernel, each effect once.
    pub unsafe_effects: Vec<crate::plugin::keys::Effect>,
    /// Each of those keys with its suffix, effects, installer banner and
    /// the plugin that registers it.
    pub unsafe_keys: Vec<crate::plugin::keys::UnsafeKey>,
    pub assertions: Vec<kconfig::Assertion>,
    pub signing_key: KeyRecord,
    pub warnings: Vec<String>,
    /// The findings of the build that the adjustments hid (code → count).
    pub suppressed: BTreeMap<String, usize>,
    pub symbol_lists: Vec<String>,
    pub source_date_epoch: i64,
    pub built_at: String,
    pub repo_sha: Option<String>,
    pub repo_dirty: Option<bool>,
    /// The lunar that made the build; `repo_sha` is the project's commit.
    pub tool: crate::tool::ToolRecord,
    /// The sources this build may use that are not lunar's defaults in
    /// their role (`kind`, `url` as written, `from`), each of which
    /// trust.toml lists (docs/en/spec/trust.md).
    pub trust: Vec<crate::config::trust::TrustUse>,
    /// Whether the stock module checks of the preflight ran: `status`
    /// (`checked`, `local`, `partial` or `unchecked`), the module set, the device data
    /// repository and commit it comes from, and the reason (docs/en/spec/devices.md).
    /// Absent for a baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<crate::device::data::StockStatus>,
    pub kmi: Option<KmiSummary>,
    pub package: Option<PackageRecord>,
    pub keep_work: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<Until>,
    /// Every module blob the embed stage wrote into a feature: the
    /// feature, the module and its group, the raw, signed and compressed
    /// digests and sizes, and the plugin that asked for it with its
    /// revision.
    pub embedded: Vec<embed::EmbeddedRecord>,
    /// The vendor module groups this build built; absent without them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_groups: Option<Vec<modgroup::GroupRecord>>,
}

/// `expect` of build.json: what the build expects of its kernel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct BuildExpect {
    /// The modules the kernel does not load.
    #[serde(default)]
    pub modules_not_loaded: ModulesNotLoaded,
}

/// The last stage of a partial build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Until {
    /// Stop after `make olddefconfig` and the fragment assertions.
    Configure,
}

#[derive(Debug, Clone)]
pub struct BaselineOutcome {
    pub dir: PathBuf,
    pub skipped: bool,
    pub record: Option<BuildRecord>,
    pub kmi: Option<KmiReport>,
}

impl BaselineOutcome {
    pub fn kmi_failed(&self) -> bool {
        self.kmi.as_ref().is_some_and(|k| !k.passed)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub jobs: u32,
    pub keep_work: bool,
    pub until: Option<Until>,
    /// Write the derived kernel types of the features with `[rust.bindgen]`
    /// into the vendor working tree (`lunar build --bless`).
    pub bless: bool,
}

fn runner_image(runner: &Runner) -> Option<String> {
    match runner {
        Runner::Container(c) => Some(c.image.reference.clone()),
        Runner::Host(_) => None,
    }
}

fn kmi_files(source: &Source, with_lists: bool) -> Vec<String> {
    let mut files = vec![source.kmi.stg.clone()];
    if with_lists {
        files.extend(source.kmi.symbol_lists.iter().cloned());
    }
    files
}

pub fn baseline(
    env: &BuildEnv,
    source: &Source,
    tag: Option<&str>,
    force: bool,
    options: Options,
) -> Result<BaselineOutcome> {
    let toolchains = toolchain_set(env.project, env.home, source, env.toolchain, env.fetcher)?;
    let resolved = ensure_source(env, source, tag)?;
    let relative = baseline_relative(&resolved.tag, &toolchains.hash);
    let dir = env.home.join(&relative)?;
    let state = baseline_state(&dir, &source.build.make_vars)?;
    if state == BaselineState::Current && !force {
        let kmi = match kmi::read_optional(&dir.join(kmi::REPORT_FILE))? {
            Some(text) => serde_json::from_str::<KmiReport>(&text).ok(),
            None => None,
        };
        return Ok(BaselineOutcome {
            dir,
            skipped: true,
            record: None,
            kmi,
        });
    }
    if state == BaselineState::Stale {
        progress::note(&format!(
            "the KMI baseline for {} was built with other make_vars; building it again",
            resolved.tag
        ));
    }
    let staging_relative = relative.with_file_name(format!(".{}.staging", toolchains.hash));
    env.home.remove_tree(&staging_relative)?;
    let staging = env.home.create_dir_all(&staging_relative)?;
    let build_id = format!("baseline-{}-{}", resolved.tag, UtcTime::now().compact());
    let job = Job {
        id: build_id.clone(),
        rerun: vec![invocation_or(|| {
            baseline_command(&source.id, &resolved.tag, force)
        })],
        source,
        tag: resolved.tag.clone(),
        commit: resolved.commit.clone(),
        source_date_epoch: resolved.epoch,
        timestamp: UtcTime::from_epoch(resolved.epoch).kernel_timestamp(),
        release_name: env.project.config.release.name.clone(),
        toolchains: toolchains.paths.clone(),
        make_vars: source.build.make_vars.clone(),
        targets: source.build.targets.clone(),
        fragments: Vec::new(),
        remove_protected: false,
        jobs: options.jobs,
        keep_work: options.keep_work,
        ccache: ccache_setup(
            env.home,
            &env.project.config.ccache,
            source,
            &toolchains.hash,
        )?,
        out_dir: staging.clone(),
        collect_image: false,
        kmi_files: kmi_files(source, false),
        expected_release: None,
        features: None,
        until_configure: false,
        progress_key: format!("baseline-{}", source.id),
    };
    let output = pipeline::run(&env.pipeline(), &job).with_context(|| {
        format!(
            "baseline build {build_id} failed; logs are in {}",
            staging.display()
        )
    })?;
    let report = kmi::check_dir(&staging, None, &source.kmi.stg, &[], &[])
        .default_code(kmi_check_details(&staging, &job.rerun))?;
    kmi::write_report(&staging, &report)?;
    let record = make_record(
        env,
        &job,
        &toolchains,
        output,
        RecordKind::Baseline,
        Some(KmiSummary::of(&report)),
        options,
    );
    fs::write(
        staging.join(BUILD_FILE),
        serde_json::to_string_pretty(&record)?,
    )
    .context("cannot write build.json")?;
    if dir.exists() {
        env.home.remove_tree(&relative)?;
    }
    env.home.rename(&staging_relative, &relative)?;
    Ok(BaselineOutcome {
        dir,
        skipped: false,
        record: Some(record),
        kmi: Some(report),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordKind {
    Baseline,
    Profile,
}

/// The commit of the build repository at `root`, abbreviated to at least
/// 8 digits; `None` outside a git work tree. `{commit}` of a channel
/// template.
pub fn build_commit(home: &Home, root: &Path) -> Option<String> {
    let tmp = home.tmp_dir().ok()?;
    git::run_in(&tmp, root, &["rev-parse", "--short=8", "HEAD"]).ok()
}

fn repo_state(env: &BuildEnv) -> (Option<String>, Option<bool>) {
    let Ok(tmp) = env.home.tmp_dir() else {
        return (None, None);
    };
    let sha = build_commit(env.home, &env.project.root);
    let dirty = git::run_in(&tmp, &env.project.root, &["status", "--porcelain"])
        .ok()
        .map(|status| !status.is_empty());
    (sha, dirty)
}

/// What a profile build records about its profile, the same for a build
/// that stops early (`--until`) and a full one: one place, so that neither
/// can leave a field out of build.json.
struct ProfileFields {
    profile: String,
    version: String,
    package_version: String,
    uname_suffix: String,
    channel: Option<release::ChannelRecord>,
    vendors: Vec<vendor::RepoRecord>,
    features: Vec<FeatureRecord>,
    not_loaded: ModulesNotLoaded,
    plugin_records: PluginRecords,
    cmdline: Option<String>,
    unsafe_keys: Vec<crate::plugin::keys::UnsafeKey>,
    /// Appended to the record's warnings.
    warnings: Vec<String>,
    /// What the preflight hid, added to the record's `suppressed`.
    suppressed: BTreeMap<String, usize>,
    /// The preflight's stock status (`stock` in build.json).
    stock: crate::device::data::StockStatus,
    /// The plugins of the staged vendor, read when it was staged.
    plugins: Vec<crate::config::trust::TrustUse>,
}

impl ProfileFields {
    fn apply(self, record: &mut BuildRecord) {
        record.profile = Some(self.profile);
        record.version = Some(self.version);
        record.package_version = Some(self.package_version);
        record.uname_suffix = Some(self.uname_suffix);
        record.channel = self.channel;
        record.vendors = self.vendors;
        record.features = self.features;
        record.expect.modules_not_loaded = self.not_loaded;
        for (plugin, values) in self.plugin_records {
            record.plugins.entry(plugin).or_default().extend(values);
        }
        record.cmdline = self.cmdline;
        record.unsafe_options = self.unsafe_keys.iter().map(|k| k.key.clone()).collect();
        record.unsafe_effects = self
            .unsafe_keys
            .iter()
            .flat_map(|k| k.effects.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        record.unsafe_keys = self.unsafe_keys;
        record.warnings.extend(self.warnings);
        levels::retain_lines(&mut record.warnings, &mut record.suppressed);
        // After the levels: no setting hides an unsafe key's warning, and a
        // build stopped early records it too.
        for key in &record.unsafe_keys {
            record.warnings.push(key.warning());
        }
        levels::add_suppressed(&mut record.suppressed, &self.suppressed);
        record.stock = Some(self.stock);
        // make_record records no plugin: only the staged vendor's count.
        record.trust = crate::config::trust::distinct(
            std::mem::take(&mut record.trust)
                .into_iter()
                .chain(self.plugins),
        );
    }
}

/// Adds the record of the build's scan `scan` to `records` when the build
/// staged a vendor, whose rows are `vendors`. A build that staged none (an
/// empty profile, or plan hooks that select nothing) still loaded the
/// vendor index for the plugins' requirements, so it has a scan of no
/// features; it plans no feature and writes no scan record, which
/// build.json never holds without a vendor record.
fn add_scan_record(
    scan: Option<&crate::kmi::scan::ScanJob>,
    vendors: &[vendor::RepoRecord],
    records: &mut PluginRecords,
) -> Result<()> {
    match scan {
        Some(scan) if !vendors.is_empty() => scan.add_record(records),
        _ => Ok(()),
    }
}

/// The build.json of a profile build, whether it stops early (`--until`)
/// or not: [`make_record`] with the profile's `fields`, made in this one
/// place so that neither build can leave them out.
fn profile_record(
    env: &BuildEnv,
    job: &Job,
    toolchains: &ToolchainSet,
    output: pipeline::JobOutput,
    kmi: Option<KmiSummary>,
    options: Options,
    fields: ProfileFields,
) -> BuildRecord {
    let mut record = make_record(
        env,
        job,
        toolchains,
        output,
        RecordKind::Profile,
        kmi,
        options,
    );
    fields.apply(&mut record);
    record
}

fn make_record(
    env: &BuildEnv,
    job: &Job,
    toolchains: &ToolchainSet,
    output: pipeline::JobOutput,
    kind: RecordKind,
    kmi: Option<KmiSummary>,
    options: Options,
) -> BuildRecord {
    let (repo_sha, repo_dirty) = repo_state(env);
    BuildRecord {
        schema_version: 2,
        build_id: job.id.clone(),
        kind: match kind {
            RecordKind::Baseline => "baseline",
            RecordKind::Profile => "profile",
        },
        profile: None,
        version: None,
        package_version: None,
        source: job.source.id.clone(),
        tag: job.tag.clone(),
        commit: job.commit.clone(),
        kernel_release: output.kernel_release,
        uname_suffix: None,
        channel: None,
        runner: env.runner.kind().as_str().to_string(),
        image_reference: runner_image(env.runner),
        jobs_requested: options.jobs,
        jobs_used: output.jobs_used,
        retries: output.retries,
        toolchain_hash: toolchains.hash.clone(),
        toolchains: toolchains.used(),
        toolchain: toolchains.record(),
        make_vars: job.make_vars.clone(),
        phases: output.phases,
        total_seconds: output.total_seconds,
        peak_rss_kb: output.peak_rss_kb,
        cgroup_peak_bytes: output.cgroup_peak_bytes,
        ccache: output.ccache,
        image_sha256: output.image_sha256,
        image_bytes: output.image_bytes,
        symvers: output.symvers,
        symvers_fallback: output.symvers_fallback,
        deleted_files: output.deleted_files,
        extra_files: output.extra_files,
        vendors: Vec::new(),
        features: Vec::new(),
        integration: output.integration,
        patches: output.patches,
        modules: output.modules,
        expect: BuildExpect::default(),
        plugins: output
            .embed_plugins
            .into_iter()
            .map(|(name, record)| {
                let mut stages = BTreeMap::new();
                if let Some(value) = record.record {
                    stages.insert("embed".to_string(), value);
                }
                if let Some(log) = record.log {
                    stages.insert("log".to_string(), serde_json::Value::String(log));
                }
                (name, stages)
            })
            .filter(|(_, stages)| !stages.is_empty())
            .collect(),
        cmdline: None,
        capabilities: job
            .features
            .as_ref()
            .map(|f| f.providers.clone())
            .unwrap_or_default(),
        runtime_checks: job
            .features
            .as_ref()
            .map(|f| runtime::resolve(&f.planned))
            .unwrap_or_default(),
        unsafe_options: Vec::new(),
        unsafe_effects: Vec::new(),
        unsafe_keys: Vec::new(),
        assertions: output.assertions,
        signing_key: output.signing_key,
        warnings: output.warnings,
        suppressed: BTreeMap::new(),
        symbol_lists: job.source.kmi.symbol_lists.clone(),
        source_date_epoch: job.source_date_epoch,
        built_at: UtcTime::now().iso(),
        repo_sha,
        repo_dirty,
        tool: crate::tool::current(),
        // Plugins come from the vendor a profile build stages and from the
        // vendors without features whose plugins act on it (its
        // ProfileFields), and so do the vendor rows of the latter: a build
        // that stages none and runs none records none.
        trust: crate::plugin::vendor::build_uses(
            env.project,
            &env.home.tmp_dir().unwrap_or_default(),
            &crate::config::lock::Lock::load(&env.project.root).unwrap_or_default(),
            &job.source.id,
            &toolchains.used(),
        ),
        stock: None,
        kmi,
        package: None,
        keep_work: job.keep_work,
        until: None,
        embedded: output.embedded,
        module_groups: output.module_groups,
    }
}

#[derive(Debug, Clone)]
pub struct BuildOutcome {
    pub dist: PathBuf,
    pub record: BuildRecord,
    /// The kernel types goldens that `lunar build --bless` wrote or removed;
    /// `None` without `--bless`.
    pub blessed: Option<Vec<pipeline::BlessedFile>>,
    /// `None` for a build stopped by `Options::until`.
    pub kmi: Option<KmiReport>,
    pub baseline: Option<BaselineOutcome>,
}

impl BuildOutcome {
    pub fn kmi_failed(&self) -> bool {
        self.kmi.as_ref().is_some_and(|k| !k.passed)
            || self
                .baseline
                .as_ref()
                .is_some_and(BaselineOutcome::kmi_failed)
    }
}

/// The `CONFIG_` lines of a profile's `[defconfig]`, in written order.
pub fn profile_defconfig_lines(profile: &Profile) -> Vec<String> {
    let mut entries: Vec<_> = profile.defconfig.iter().collect();
    entries.sort_by_key(|(_, value)| value.span().start);
    entries
        .into_iter()
        .map(|(symbol, value)| format!("CONFIG_{symbol}={}", value.get_ref()))
        .collect()
}

pub fn profile_fragments(
    project: &Project,
    profile: &Profile,
    suffix_config: &BTreeMap<String, String>,
) -> Result<Vec<Fragment>> {
    let mut fragments = vec![Fragment {
        name: "lunar-version".to_string(),
        text: suffix_config
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect(),
        origins: BTreeMap::new(),
    }];
    let mut inline = String::new();
    let mut inline_origins = BTreeMap::new();
    for (index, entry) in profile.config.iter().enumerate() {
        if let Some(request) = kconfig::parse_line(entry) {
            inline.push_str(entry.trim());
            inline.push('\n');
            inline_origins.insert(request.symbol, profile.config_entry_file(entry));
            continue;
        }
        let path = project.root.join(entry);
        let text = fs::read_to_string(&path).map_err(|err| {
            ConfigError::new(format!(
                "profile {}: config entry {entry:?} is neither a CONFIG_ line nor a readable fragment file: {err}",
                profile.name
            ))
        })?;
        let origins = text
            .lines()
            .enumerate()
            .filter_map(|(i, line)| {
                kconfig::parse_line(line).map(|r| (r.symbol, format!("{entry}:{}", i + 1)))
            })
            .collect();
        fragments.push(Fragment {
            name: format!("profile-{}", index + 1),
            text,
            origins,
        });
    }
    // `[defconfig]` in written order, then the device layers' values the
    // profile does not set.
    for line in profile_defconfig_lines(profile) {
        if let Some(request) = kconfig::parse_line(&line) {
            let origin =
                match profile.defconfig_origin(request.symbol.trim_start_matches("CONFIG_")) {
                    Some((file, Some(at))) => format!("{file}:{at}"),
                    Some((file, None)) => file,
                    None => profile.file(),
                };
            inline_origins.insert(request.symbol, origin);
        }
        inline.push_str(&line);
        inline.push('\n');
    }
    for line in &profile.layer_config {
        if let Some(request) = kconfig::parse_line(line)
            && let Some(origin) = profile.layer_config_origins.get(&request.symbol)
        {
            inline_origins.insert(request.symbol, origin.clone());
        }
        inline.push_str(line);
        inline.push('\n');
    }
    if !inline.is_empty() {
        fragments.push(Fragment {
            name: "profile-inline".to_string(),
            text: inline,
            origins: inline_origins,
        });
    }
    Ok(fragments)
}

/// By plugin name, what build.json records of it besides its embed
/// stage: the `record` of its configure hook (`configure`) and its judged
/// `requires` (`requires`).
pub type PluginRecords = BTreeMap<String, BTreeMap<String, serde_json::Value>>;

#[derive(Debug)]
pub struct ResolvedFeatures {
    /// Where each repository with features of the build is staged.
    pub view: staged::StagedView,
    /// The record of each staged repository, lunar's first.
    pub records: Vec<vendor::RepoRecord>,
    /// The menus of the generated `lunar/Kconfig`: the main one titled
    /// with the `name` of lunar's root vendor, and one for each other
    /// repository with features.
    pub menu: feature::Menu,
    pub planned: Vec<feature::PlannedFeature>,
    /// The planned features that are private, which external release
    /// channels refuse.
    pub private: Vec<release::PrivateFeature>,
    /// The modules the configure hooks report as not loaded.
    pub not_loaded: ModulesNotLoaded,
    /// The `record` of each configure hook that gave one, by plugin.
    pub plugin_records: PluginRecords,
    pub providers: Providers,
    /// The module groups of the device layers with the selected features'
    /// values and replaced modules; empty without a device.
    pub module_groups: Vec<ResolvedGroup>,
    /// The embed plugins a build of the plan runs, by name.
    pub embed_hooks: Vec<String>,
    /// Name-resolution warnings plus W-OFF and W-DEP planning warnings.
    pub warnings: Vec<String>,
    /// The planned features whose final `enable` is off (or cannot be
    /// told): build.json records them as not active.
    pub inactive: std::collections::BTreeSet<String>,
    /// The plan hooks that selected each feature, by ID, in the order they
    /// ran; a feature that a layer or a key also selects keeps them.
    pub hook_selects: HookSelects,
    /// The configure hook that set each option, by feature ID and option.
    pub option_sources: OptionSources,
}

/// The plan hooks that selected each feature, by feature ID.
pub type HookSelects = BTreeMap<String, Vec<HookSource>>;

/// The configure hook that set each option, by feature ID and option name.
pub type OptionSources = BTreeMap<String, BTreeMap<String, HookSource>>;

/// The plugin of a hook that selected a feature or set an option: the one
/// that ran, the project's own where it overrides a vendor's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookSource {
    pub plugin: String,
    /// Its plugin.toml ([`crate::plugin::hook::manifest_file`]).
    pub file: String,
}

impl HookSource {
    fn of(output: &crate::plugin::hook::HookOutput) -> Self {
        Self {
            plugin: output.plugin.clone(),
            file: output.file.clone(),
        }
    }
}

/// Resolves feature references by name against the vendor index: each
/// reference becomes one reference per resolved ID, keeping its mode. The
/// names go through [`VendorIndex::resolve`], which takes a plain list of
/// names from any source. Profiles must name features by ID: an alias is an
/// error here (spec §7.3); aliases stay for reading old build.json files and
/// for the `lunar vendor` commands.
pub fn resolve_refs(
    index: &VendorIndex,
    refs: &[FeatureRef],
) -> Result<(Vec<FeatureRef>, Vec<String>), ConfigError> {
    let names: Vec<String> = refs.iter().map(|r| r.name.clone()).collect();
    let resolved = index.resolve(&names)?;
    let aliases: Vec<String> = resolved
        .names
        .iter()
        .filter(|n| n.is_alias())
        .map(|n| {
            format!(
                "feature name {} is an old name (alias) of {}; profiles must use the ID{}",
                n.name,
                n.ids.join(", "),
                if n.ids.len() == 1 { "" } else { "s" }
            )
        })
        .collect();
    if !aliases.is_empty() {
        return Err(ConfigError::many(aliases)
            .with_hint("replace feature aliases with their IDs in the profile"));
    }
    let refs = refs
        .iter()
        .zip(&resolved.names)
        .flat_map(|(feature, name)| {
            name.ids.iter().map(|id| FeatureRef {
                name: id.clone(),
                mode: feature.mode,
            })
        })
        .collect();
    Ok((refs, resolved.warnings))
}

/// The `E-PLUGIN-DIRECT` lines of the features of `refs` that the profile
/// or a board layer names and that name a plugin: only that plugin selects
/// them. A feature that a layer names and a later `exclude` drops counts
/// too: writing it is the error. Each line is a [`Problem`] at the entry of
/// the layer that names the feature.
pub(crate) fn plugin_direct(
    index: &VendorIndex,
    profile: &Profile,
    refs: &[FeatureRef],
) -> Vec<String> {
    let subject = format!("profile {}", profile.name);
    let named = refs.iter().filter_map(|r| {
        let plugin = index.plugin_of(&r.name)?;
        let (file, line) = profile
            .feature_origin(&r.name)
            .unwrap_or_else(|| (profile.file(), None));
        Some(direct_line(&file, line, &subject, &r.name, plugin))
    });
    let excluded = profile
        .excluded_origins
        .iter()
        .filter(|(id, _)| !refs.iter().any(|r| &r.name == *id))
        .filter_map(|(id, (file, line))| {
            let plugin = index.plugin_of(id)?;
            Some(direct_line(file, *line, &subject, id, plugin))
        });
    named.chain(excluded).collect()
}

/// The error of the `E-PLUGIN-DIRECT` lines `named`.
fn plugin_direct_error(profile: &Profile, named: Vec<String>) -> anyhow::Error {
    ConfigError::many(named)
        .with_code("config.invalid")
        .with_hint("remove the line: the plugin that the feature names selects it (a relation such as requires may still name it)")
        .with_next(format!("lunar profile show {}", profile.name))
        .into()
}

/// One `E-PLUGIN-DIRECT` line: line `line` of `file` names feature `id`,
/// which names `plugin`; `subject` is the profile or the device the layers
/// belong to (`profile <name>`, `device <id>`).
pub(crate) fn direct_line(
    file: &str,
    line: Option<usize>,
    subject: &str,
    id: &str,
    plugin: &str,
) -> String {
    Problem::new(
        codes::E_PLUGIN_DIRECT,
        Some(id),
        file,
        format!(
            "{subject} names feature {id}, which names plugin {plugin}: remove the line; plugin {plugin} selects it"
        ),
    )
    .at_line(line)
    .to_string()
}

/// The error of the selected features' check problems, one line each; `at`
/// is the file and line of the first.
fn problems_error(profile: &Profile, problems: &[&Problem]) -> ConfigError {
    let err = ConfigError::many(
        problems
            .iter()
            .map(|problem| format!("profile {}: {problem}", profile.name))
            .collect(),
    );
    match problems.first() {
        Some(first) => err.with_at(location(&first.file, first.line, None)),
        None => err,
    }
}

/// Index the vendor source, resolve the profile's feature names to IDs,
/// check the selected v2 features, export the resolved features (plus the
/// shared `include/` directory and the allow/ directories), then load and
/// plan them, with the build hooks of `hooks` (see
/// [`resolve_features_with`]). `generate_modinfo` is `[general]
/// generate_modinfo` of `lunar.toml`, which the v2 checks depend on.
/// `profile_config` is the merged device/profile fragment sequence also
/// passed to the pipeline's final `.config` assertions.
pub fn resolve_features(
    profile: &Profile,
    source: &Source,
    profile_config: &[Fragment],
    generate_modinfo: bool,
    hooks: &mut BuildHooks<'_>,
    load_index: &mut dyn FnMut() -> Result<VendorIndex>,
    stage: &mut dyn FnMut(&VendorIndex, &[String]) -> Result<vendor::Staged>,
) -> Result<Option<ResolvedFeatures>> {
    resolve_features_with(
        profile,
        source,
        profile_config,
        generate_modinfo,
        &embed::ModuleGroups::default(),
        hooks,
        load_index,
        stage,
    )
}

/// [`resolve_features`] for a build with the module groups `groups` of its
/// device. With lunar-built groups no unsafe key may be on, the device
/// needs module sets, and exactly one selected builtin feature declares a
/// blob directory (the consumer), whose vendor's embed plugin the build
/// has; a consumer without such groups is an error, and so is a module
/// feature with `generated` entries or a vendor of a selected feature with
/// them whose embed plugin is missing or shadowed by a project plugin.
///
/// The build hooks of plugins (protocol v2) run here, and only for a
/// profile that names a feature, selects one with a key, writes a
/// registered key, has layer relations or selects a lunar-built module
/// group: the first pass
/// plans without them, then every `plan` hook runs once on the planned
/// features and what it selects goes in at the front of the features, and
/// the features are planned again. The
/// `configure` hooks run on the final plan: the options they set are added
/// to the layers' option values and the features are planned once more,
/// and what they `expect` becomes [`ResolvedFeatures::not_loaded`].
#[expect(
    clippy::too_many_arguments,
    reason = "the inputs of one feature resolution and its build hooks"
)]
pub fn resolve_features_with(
    profile: &Profile,
    source: &Source,
    profile_config: &[Fragment],
    generate_modinfo: bool,
    groups: &embed::ModuleGroups,
    hooks: &mut BuildHooks<'_>,
    load_index: &mut dyn FnMut() -> Result<VendorIndex>,
    stage: &mut dyn FnMut(&VendorIndex, &[String]) -> Result<vendor::Staged>,
) -> Result<Option<ResolvedFeatures>> {
    let checked_keys = profile.checked_keys()?;
    let key_selects = &checked_keys.selects;
    if profile.features.is_empty()
        && key_selects.is_empty()
        && checked_keys.values.is_empty()
        && profile.layer_relations.is_empty()
        && groups.groups.is_empty()
    {
        // No hook stage runs, but a plugin that manages the build still
        // needs what it requires, and a feature that names a plugin is not
        // named even when an `exclude` drops it again.
        let project = matches!(hooks, BuildHooks::Project { .. });
        if project || !profile.excluded_origins.is_empty() {
            let index = load_index()?;
            let named = plugin_direct(&index, profile, &[]);
            if !named.is_empty() {
                return Err(plugin_direct_error(profile, named));
            }
            if project {
                hooks.check_requires(&index)?;
            }
        }
        return Ok(None);
    }
    groups.check(&profile.name, &checked_keys.unsafe_names())?;
    let index = load_index()?;
    let hook_groups = groups.hook_groups(&index);
    relations::validate_layers(&index, &profile.layer_relations)?;
    let (mut refs, mut warnings) = resolve_refs(&index, &profile.features).map_err(|err| {
        // Keep the code, place and fix of the inner error (an alias names
        // its ID); the generic hint only fills a missing one.
        let mut details = err.details;
        details.hint.get_or_insert_with(|| {
            "use existing feature IDs in the profile and check unreadable manifests".to_string()
        });
        ConfigError {
            problems: err
                .problems
                .into_iter()
                .map(|problem| format!("profile {}: {problem}", profile.name))
                .collect(),
            details,
        }
    })?;
    // A feature marked [unsafe] comes only from its key: neither the
    // profile nor a board layer may name it.
    let direct: Vec<String> = refs
        .iter()
        .filter_map(|r| {
            let key = crate::plugin::keys::unsafe_marker(&index, &r.name)?.key;
            let origin = profile
                .feature_origin(&r.name)
                .map_or_else(|| profile.file(), |(file, line)| location(file, line, None));
            Some(format!(
                "{} {origin}: profile {} selects feature {} directly; only the unsafe key [unsafe] {key} = true selects it",
                codes::E_UNSAFE_DIRECT,
                profile.name,
                r.name
            ))
        })
        .collect();
    if !direct.is_empty() {
        return Err(ConfigError::many(direct)
            .with_code("config.invalid")
            .with_hint("remove the feature from the profile and the board layers, and turn on its unsafe key instead")
            .with_next(format!("lunar profile show {}", profile.name))
            .into());
    }
    let named = plugin_direct(&index, profile, &refs);
    if !named.is_empty() {
        return Err(plugin_direct_error(profile, named));
    }
    // The features the profile's keys select, after the ones it names, so
    // a key's feature (and its patches) stays last among the features.
    for feature in key_selects {
        if !refs.iter().any(|r| &r.name == feature) {
            refs.push(FeatureRef {
                name: feature.clone(),
                mode: FeatureMode::Builtin,
            });
        }
    }
    let unserved: Vec<String> = refs
        .iter()
        .filter_map(|r| {
            let vendor = index.vendor_entry_of(&r.name)?;
            (!vendor.serves(&source.kmi.branch)).then(|| {
                format!(
                    "profile {}: feature {} belongs to vendor {}, which does not serve branch {} (it serves {})",
                    profile.name,
                    r.name,
                    vendor.id(),
                    source.kmi.branch,
                    vendor.manifest.branches.join(", ")
                )
            })
        })
        .collect();
    if !unserved.is_empty() {
        return Err(ConfigError::many(unserved)
            .with_code("vendor.branch_unsupported")
            .with_hint("select features of vendors that serve the profile's kernel branch, or add the branch to the vendor's branches")
            .with_next("lunar vendor show")
            .into());
    }
    // The option values the layers write, by the IDs their names resolve to.
    let mut layer_config = feature::LayerConfig::new();
    for entry in profile.features.entries() {
        if entry.config.is_empty() {
            continue;
        }
        for name in index.resolve(std::slice::from_ref(&entry.name))?.names {
            for id in name.ids {
                layer_config
                    .entry(id)
                    .or_default()
                    .extend(entry.config.iter().cloned());
            }
        }
    }
    let mut names: Vec<String> = refs.iter().map(|f| f.name.clone()).collect();
    if index.has_include {
        names.push(index::INCLUDE_DIR.to_string());
    }
    // The exemption entries and budgets that the build's source checks read.
    names.extend(index.allow_dirs.iter().map(|dir| {
        if dir.is_empty() {
            crate::allow::ALLOW_DIR.to_string()
        } else {
            format!("{dir}/{}", crate::allow::ALLOW_DIR)
        }
    }));
    // What the Rust runtime provider declares reaches Kbuild and bindgen:
    // checked before anything is planned.
    rust_runtime::of(&index)?;
    // Resolve the capability interface once, while the index is available.
    let available: BTreeMap<_, _> = Capability::ALL
        .into_iter()
        .map(|capability| Ok((capability, index::provider(&index, capability)?)))
        .collect::<Result<_>>()?;
    // The plan hooks run once, on the first plan (or on no feature at all).
    let mut planned_hooks = false;
    let mut hook_selects = HookSelects::new();
    if refs.is_empty() {
        planned_hooks = true;
        let outputs = hooks.run(
            &index,
            &hook_input(
                profile,
                source,
                checked_keys,
                Stage::Plan,
                &[],
                &groups.sets,
                &hook_groups,
            ),
        )?;
        let added = add_hook_selections(&outputs, &mut refs, &mut warnings, &mut hook_selects);
        if added.is_empty() {
            return Ok(None);
        }
        names.extend(added);
    }
    loop {
        let ids: Vec<String> = refs.iter().map(|r| r.name.clone()).collect();
        // The providers the build adds need their key too, if marked.
        let unkeyed: Vec<String> = ids
            .iter()
            .filter(|id| !key_selects.contains(id))
            .filter_map(|id| {
                let key = crate::plugin::keys::unsafe_marker(&index, id)?.key;
                Some(format!(
                    "{} {id}/{}: profile {}: the build adds feature {id} as a capability provider, but only the unsafe key [unsafe] {key} = true selects it",
                    codes::E_UNSAFE_DIRECT,
                    feature::MANIFEST_FILE,
                    profile.name
                ))
            })
            .collect();
        if !unkeyed.is_empty() {
            return Err(ConfigError::many(unkeyed)
                .with_code("config.invalid")
                .with_hint("a feature marked [unsafe] cannot provide a capability that the build turns on by itself; move the capability to an unmarked feature")
                .into());
        }
        let errors: Vec<&Problem> = index.errors_of(&ids).collect();
        if !errors.is_empty() {
            return Err(problems_error(profile, &errors).into());
        }
        let mut checked = manifest::check_selected(&index, &ids, generate_modinfo)?;
        // Nothing is exported while a check fails, except W-SPDX: the staged allow/
        // directories decide whether its file is imported code.
        let errors: Vec<&Problem> = checked
            .iter()
            .filter(|p| p.is_error() && p.code != codes::W_SPDX)
            .collect();
        if !errors.is_empty() {
            return Err(problems_error(profile, &errors).into());
        }
        for (capability, provider) in &available {
            if capability.requires_builtin()
                && let Some(provider) = provider
                && refs
                    .iter()
                    .any(|r| r.name == provider.id && r.mode != FeatureMode::Builtin)
            {
                return Err(ConfigError::new(format!(
                    "{} {} provider {} must be selected in builtin mode",
                    codes::E_PROV,
                    capability.as_str(),
                    provider.id
                ))
                .with_hint("select the provider in builtin mode")
                .into());
            }
        }
        // Keep unselected targets' option metadata available to the Kconfig
        // renderer, including when an inactive source may omit its target.
        let mut export_names = names.clone();
        let mut header_targets = BTreeSet::new();
        for id in &ids {
            if let Some(text) = index.features[id].texts.get(feature::MANIFEST_FILE) {
                let manifest = manifest::Manifest::parse(text).map_err(|e| {
                    ConfigError::new(e.0)
                        .with_at(crate::infra::error::location(
                            format!("{id}/{}", feature::MANIFEST_FILE),
                            None,
                            None,
                        ))
                        .with_hint("fix the feature manifest syntax and fields")
                })?;
                header_targets.extend(
                    feature::header_targets(&manifest)
                        .filter(|target| !ids.contains(target))
                        .cloned(),
                );
                for target in manifest
                    .relations
                    .requires
                    .iter()
                    .chain(&manifest.relations.optional)
                {
                    if !ids.contains(target)
                        && index
                            .features
                            .get(target)
                            .is_some_and(|f| f.texts.contains_key(index::CONFIG_FILE))
                    {
                        let path = format!("{target}/{}", index::CONFIG_FILE);
                        if !export_names.contains(&path) {
                            export_names.push(path);
                        }
                    }
                }
            }
        }
        for target in &header_targets {
            if let Some(target) = index.features.get(target) {
                for path in
                    feature::header_exports(target, manifest::vendor_in(&index, &target.id))?
                {
                    if !export_names.contains(&path) {
                        export_names.push(path);
                    }
                }
            }
        }
        // The unselected header targets install their headers too.
        let refused = feature::target_header_problems(&index, &header_targets)?;
        if !refused.is_empty() {
            let errors: Vec<&Problem> = refused.iter().collect();
            return Err(problems_error(profile, &errors).into());
        }
        let staged = stage(&index, &export_names)?;
        // The staged view holds the bytes the index holds for these
        // features: without a project to set the scan up, the index's facts
        // stand for its own.
        let facts = match hooks.project() {
            Some((project, home)) => {
                let scanned = crate::build::facts::scan_staged(
                    &crate::build::facts::Setup { project, home },
                    &index,
                    &staged.view,
                    &ids,
                )?;
                crate::build::facts::staged(&index, &scanned, &ids)?
            }
            None => crate::build::facts::by_id(&index)?,
        };
        binding::check_staged(&index, &staged.view, &ids, &export_names)?;
        // Imported code keeps its upstream header: the `imported` entries of the staged
        // allow/ directories cover its W-SPDX, as in `lunar vendor check`.
        vendor::without_imported_spdx(&staged.view, &index, &mut checked)?;
        let errors: Vec<&Problem> = checked.iter().filter(|p| p.is_error()).collect();
        if !errors.is_empty() {
            return Err(problems_error(profile, &errors).into());
        }
        // The staged view holds no vendor.toml: the index names each feature's vendor.
        let specs = feature::load_specs_with(
            &staged.view,
            &refs,
            generate_modinfo,
            manifest::Vendors::Indexed(&index),
            &facts,
        )?;
        let plan = |refs: &[FeatureRef], config: &feature::LayerConfig| {
            feature::plan_with_config(
                refs,
                &specs,
                source,
                &profile.name,
                &[],
                profile_config,
                feature::PlanLayers {
                    relations: &profile.layer_relations,
                    config,
                },
            )
        };
        let mut planned = plan(&refs, &layer_config)?;
        if !planned_hooks {
            planned_hooks = true;
            let features = hook_features(&index, &planned, false);
            let outputs = hooks.run(
                &index,
                &hook_input(
                    profile,
                    source,
                    checked_keys,
                    Stage::Plan,
                    &features,
                    &groups.sets,
                    &hook_groups,
                ),
            )?;
            let added = add_hook_selections(&outputs, &mut refs, &mut warnings, &mut hook_selects);
            if !added.is_empty() {
                names.extend(added);
                continue;
            }
        }
        let features = hook_features(&index, &planned, true);
        let configured = hooks.run(
            &index,
            &hook_input(
                profile,
                source,
                checked_keys,
                Stage::Configure,
                &features,
                &groups.sets,
                &[],
            ),
        )?;
        for output in &configured {
            warnings.extend(
                output
                    .warnings
                    .iter()
                    .map(|w| crate::plugin::hook::warning_line(output, w)),
            );
        }
        if let Some(config) = hook_config(profile, &layer_config, &configured)? {
            planned = plan(&refs, &config)?;
        }
        let mut option_sources = OptionSources::new();
        for output in &configured {
            for (id, values) in &output.options {
                for key in values.keys() {
                    option_sources
                        .entry(id.clone())
                        .or_default()
                        .insert(key.clone(), HookSource::of(output));
                }
            }
        }
        let not_loaded = ModulesNotLoaded::of(&configured);
        not_loaded.check_built(&planned)?;
        let mut plugin_records = PluginRecords::new();
        for output in &configured {
            if let Some(record) = &output.record {
                plugin_records
                    .entry(output.plugin.clone())
                    .or_default()
                    .insert("configure".to_string(), record.clone());
            }
        }
        let providers: Providers = available
            .iter()
            .filter(|(capability, _)| capability.recorded())
            .filter_map(|(capability, provider)| {
                let provider = (*provider)?;
                planned.iter().find(|f| f.spec.name == provider.id)?;
                Some((
                    *capability,
                    ProviderRecord {
                        id: provider.id.clone(),
                    },
                ))
            })
            .collect();
        capability::check_rust_runtime(&planned, &providers)?;
        let requested = feature::config_requests(&planned, &[], profile_config);
        let relations = relations::check_with_layers(
            &index,
            &planned,
            &requested,
            &not_loaded,
            &profile.layer_relations,
        )?;
        let errors: Vec<String> = relations
            .iter()
            .filter(|p| p.is_error())
            .map(|p| format!("profile {}: {p}", profile.name))
            .collect();
        if !errors.is_empty() {
            return Err(ConfigError::many(errors).into());
        }
        warnings.extend(
            checked
                .iter()
                .chain(&relations)
                .filter(|p| {
                    // The notes of these checks stay in `lunar vendor check`
                    // (the kernel symbols, for one, are never checked here),
                    // except N-STOCK and N-OFF. A lint that --warn lowered is shown, and
                    // a hidden lint or warning goes on to be counted.
                    matches!(
                        p.code,
                        codes::W_DEP
                            | codes::W_OFF
                            | codes::N_STOCK
                            | codes::N_OFF
                            | codes::W_REDUNDANT
                    ) || p.level == problem::Level::Warning
                        || (levels::hidden(p.code)
                            && matches!(
                                problem::class_of(p.code),
                                Some(problem::Class::Lint | problem::Class::Warning)
                            ))
                })
                .map(ToString::to_string),
        );
        let active = relations::active_names(&planned, &requested);
        warnings.extend(hooks.off_lines(
            &index,
            &format!("the build of profile {}", profile.name),
            &active,
        )?);
        let inactive = planned
            .iter()
            .map(|f| f.spec.name.clone())
            .filter(|name| !active.contains(name))
            .collect();
        let module_groups = feature_module_groups(&index, profile, &planned)?;
        let embed_hooks = embed_resolution(&index, profile, &planned, groups, hooks)?;
        for (plugin, judged) in hooks.requires(&index, &embed_hooks)? {
            plugin_records
                .entry(plugin)
                .or_default()
                .insert("requires".to_string(), serde_json::to_value(judged)?);
        }
        // The submenus in the order of the staged repositories.
        let mut menu = index.menu();
        let repos = staged.view.repos();
        menu.subs
            .sort_by_key(|sub| repos.iter().position(|r| r.namespace == sub.namespace));
        return Ok(Some(ResolvedFeatures {
            inactive,
            view: staged.view,
            records: staged.records,
            menu,
            private: vendor::private_features(&index, planned.iter().map(|f| f.spec.name.as_str())),
            planned,
            not_loaded,
            plugin_records,
            providers,
            module_groups,
            embed_hooks,
            warnings,
            hook_selects,
            option_sources,
        }));
    }
}

/// The selected builtin features with `generated` entries, in plan order:
/// the targets of the embed stage.
pub fn embed_targets(planned: &[feature::PlannedFeature]) -> Vec<&feature::PlannedFeature> {
    planned
        .iter()
        .filter(|f| f.mode == FeatureMode::Builtin && !f.spec.v2.build.flags.generated.is_empty())
        .collect()
}

/// The embed checks of a resolution: module features declare no
/// `generated`; with lunar-built groups exactly one target declares a blob
/// directory, and without them none does; the embed plugin that each
/// target names is in the build, not shadowed
/// ([`crate::plugin::hook::HookPlugins::embed_assignment`]). Returns the
/// names of the embed plugins a build would run.
fn embed_resolution(
    index: &VendorIndex,
    profile: &Profile,
    planned: &[feature::PlannedFeature],
    groups: &embed::ModuleGroups,
    hooks: &mut BuildHooks<'_>,
) -> Result<Vec<String>> {
    let module_mode: Vec<String> = planned
        .iter()
        .filter(|f| f.mode == FeatureMode::Module && !f.spec.v2.build.flags.generated.is_empty())
        .map(|f| {
            format!(
                "profile {}: feature {} is selected as a module and declares generated files; embed plugins write only builtin features",
                profile.name, f.spec.name
            )
        })
        .collect();
    if !module_mode.is_empty() {
        return Err(ConfigError::many(module_mode)
            .with_code("config.invalid")
            .with_hint("select the feature in builtin mode")
            .into());
    }
    let targets = embed_targets(planned);
    let consumers: Vec<&str> = targets
        .iter()
        .filter(|f| {
            manifest::generated::parse(&f.spec.v2.build.flags.generated)
                .0
                .blob_dir
                .is_some()
        })
        .map(|f| f.spec.name.as_str())
        .collect();
    let group_ids = || {
        groups
            .groups
            .iter()
            .map(|g| g.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let problem = match (groups.groups.is_empty(), consumers.as_slice()) {
        (true, []) | (false, [_]) => None,
        (true, found) => Some(format!(
            "profile {}: feature {} embeds module blobs, but the profile's device selects no module group that lunar builds",
            profile.name,
            found.join(", ")
        )),
        (false, []) => Some(format!(
            "profile {}: the module groups {} that lunar builds need a selected builtin feature with a blob directory in generated, and none is selected",
            profile.name,
            group_ids()
        )),
        (false, found) => Some(format!(
            "profile {}: the module groups {} need exactly one selected feature with a blob directory, and {} declare one",
            profile.name,
            group_ids(),
            found.join(", ")
        )),
    };
    if let Some(problem) = problem {
        return Err(ConfigError::new(problem)
            .with_code("config.invalid")
            .with_hint("select one feature that embeds the module groups (core/module_swap) exactly when the device selects module groups that lunar builds")
            .with_next(format!("lunar profile show {} --resolved", profile.name))
            .into());
    }
    // The same assignment the embed stage runs: each target to the plugin
    // it names, as this build finds it.
    let ids: Vec<&str> = targets.iter().map(|f| f.spec.name.as_str()).collect();
    match hooks.embed_assignment(index, &ids)? {
        Ok(runs) => Ok(runs.into_iter().map(|(name, _)| name).collect()),
        Err(lines) => Err(ConfigError::many(
            lines
                .into_iter()
                .map(|line| format!("profile {}: {line}", profile.name))
                .collect(),
        )
        .with_code("build.embed_incomplete")
        .with_hint("lock the vendor whose embed plugin the message names, or rename the project plugin that shadows it")
        .with_next("lunar vendor lock")
        .with_next("lunar plugin list")
        .with_exit_code(crate::infra::report::EXIT_CONFIG)
        .into()),
    }
}

/// The input of the build hooks of `stage` of a build of `profile`.
fn hook_input<'a>(
    profile: &'a Profile,
    source: &'a Source,
    keys: &'a crate::plugin::keys::CheckedKeys,
    stage: Stage,
    features: &'a [lunar_plugin_api::HookFeature],
    sets: &'a [String],
    groups: &'a [lunar_plugin_api::HookGroup],
) -> HookInput<'a> {
    HookInput {
        stage,
        profile: Some(&profile.name),
        branch: &source.kmi.branch,
        device: profile.device.as_deref(),
        keys,
        features,
        sets,
        groups,
    }
}

/// The features of a plan as the build hooks see them; `options` for
/// `configure`.
fn hook_features(
    index: &VendorIndex,
    planned: &[feature::PlannedFeature],
    options: bool,
) -> Vec<lunar_plugin_api::HookFeature> {
    planned
        .iter()
        .map(|f| {
            crate::plugin::hook::hook_feature(
                index,
                &f.spec.name,
                f.mode,
                &f.spec.replaces_modules,
                options.then(|| crate::plugin::hook::hook_options(&f.spec.v2.options)),
            )
        })
        .collect()
}

/// Inserts what the plan hooks select at the front, in plugin order, each
/// feature once and only if not selected yet, in builtin mode; their
/// warnings go to `warnings`. Returns the added IDs.
///
/// The front, because a selected feature is often one that other features
/// order themselves after (`optional`): placed first, it delays none of
/// them, and the order of the features the profile names stays as it is.
fn add_hook_selections(
    outputs: &[crate::plugin::hook::HookOutput],
    refs: &mut Vec<FeatureRef>,
    warnings: &mut Vec<String>,
    selects: &mut HookSelects,
) -> Vec<String> {
    let mut added: Vec<String> = Vec::new();
    for output in outputs {
        warnings.extend(
            output
                .warnings
                .iter()
                .map(|w| crate::plugin::hook::warning_line(output, w)),
        );
        for id in &output.select {
            selects
                .entry(id.clone())
                .or_default()
                .push(HookSource::of(output));
            if refs.iter().any(|r| &r.name == id) || added.contains(id) {
                continue;
            }
            added.push(id.clone());
        }
    }
    for (offset, id) in added.iter().enumerate() {
        refs.insert(
            offset,
            FeatureRef {
                name: id.clone(),
                mode: FeatureMode::Builtin,
            },
        );
    }
    added
}

/// The layers' option values plus those the configure hooks set, or
/// `None` when they set none. A value that the profile or a board layer
/// also sets, or that two plugins set, is a `config.invalid` error naming
/// both.
fn hook_config(
    profile: &Profile,
    layer_config: &feature::LayerConfig,
    outputs: &[crate::plugin::hook::HookOutput],
) -> Result<Option<feature::LayerConfig>, ConfigError> {
    let mut config = layer_config.clone();
    let mut set_by: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut problems = Vec::new();
    for output in outputs {
        let subject = format!("plugin {} ({})", output.plugin, output.from);
        for (id, values) in &output.options {
            for (key, value) in values {
                if layer_config
                    .get(id)
                    .is_some_and(|settings| settings.iter().any(|s| &s.key == key))
                {
                    let at = profile
                        .feature_origin(id)
                        .map_or_else(|| profile.file(), |(file, line)| location(file, line, None));
                    problems.push(format!(
                        "profile {}: option {key} of feature {id} is set both by the features entry of {id} ({at}) and by {subject}; one of them must leave it",
                        profile.name
                    ));
                    continue;
                }
                if let Some(other) = set_by.get(&(id.clone(), key.clone())) {
                    problems.push(format!(
                        "profile {}: option {key} of feature {id} is set both by {other} and by {subject}",
                        profile.name
                    ));
                    continue;
                }
                set_by.insert((id.clone(), key.clone()), subject.clone());
                config
                    .entry(id.clone())
                    .or_default()
                    .push(crate::config::features::Setting {
                        key: key.clone(),
                        value: toml_value(value),
                        offset: None,
                    });
            }
        }
    }
    if !problems.is_empty() {
        return Err(ConfigError::many(problems)
            .with_code("config.invalid")
            .with_hint("remove the option from the profile or the board layer: the plugin sets it")
            .with_next(format!("lunar profile show {} --resolved", profile.name)));
    }
    Ok((!set_by.is_empty()).then_some(config))
}

/// A JSON value of a hook's option as TOML: the runner already checked
/// that it fits the option's type (a bool, an integer or a string).
fn toml_value(value: &serde_json::Value) -> toml::Value {
    match value {
        serde_json::Value::Bool(b) => toml::Value::Boolean(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(toml::Value::Integer)
            .unwrap_or_else(|| toml::Value::String(n.to_string())),
        serde_json::Value::String(s) => toml::Value::String(s.clone()),
        other => toml::Value::String(other.to_string()),
    }
}

/// The module groups of the device layers with what the selected features
/// give them: the `[integrate] module_group_config` values of every
/// feature, and the modules a builtin feature replaces. A feature value
/// that differs from a layer's is a `module_groups.conflict` error.
fn feature_module_groups(
    index: &VendorIndex,
    profile: &Profile,
    planned: &[feature::PlannedFeature],
) -> Result<Vec<ResolvedGroup>> {
    let mut groups = profile.layer_module_groups.clone();
    if groups.is_empty() {
        return Ok(groups);
    }
    let contributions: Vec<FeatureContribution> = planned
        .iter()
        .map(|planned| {
            let id = &planned.spec.name;
            let text = index
                .features
                .get(id)
                .and_then(|f| f.texts.get(feature::MANIFEST_FILE));
            let mut values: Vec<_> = planned
                .spec
                .v2
                .manifest
                .integrate
                .module_group_config
                .iter()
                .collect();
            values.sort_by_key(|(_, value)| value.span().start);
            let config = values
                .into_iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        value.get_ref().clone(),
                        text.map(|t| problem::line_of(t, value.span().start)),
                    )
                })
                .collect();
            FeatureContribution {
                id: id.clone(),
                file: format!("{id}/{}", feature::MANIFEST_FILE),
                config,
                replaces_modules: match planned.mode {
                    FeatureMode::Builtin => planned.spec.replaces_modules.clone(),
                    FeatureMode::Module => Vec::new(),
                },
            }
        })
        .collect();
    module_groups::apply_features(&mut groups, &contributions)?;
    Ok(groups)
}

/// The vendor module groups a build makes: the groups of the device
/// layers that lunar builds (directories of the vendor repository, and
/// groups of source repository vendors with `[msm]`), with their location.
/// A profile without a device has none, so its build never reads a
/// `group.toml` or touches an external; the groups that the scripts build
/// are neither planned nor fetched either.
pub fn device_groups(device: Option<&ResolvedDevice>) -> Vec<ResolvedGroup> {
    device
        .into_iter()
        .flat_map(|d| &d.module_group_configs)
        .filter(|g| g.built_by == BuiltBy::Lunar)
        .cloned()
        .collect()
}

/// The IDs of [`device_groups`], as the plan lists them.
pub fn device_group_dirs(device: Option<&ResolvedDevice>) -> Vec<String> {
    device_groups(device).into_iter().map(|g| g.id).collect()
}

/// Reads and fetches the group jobs of the groups.
pub type PrepareGroups<'a> =
    dyn FnMut(&VendorIndex, &[ResolvedGroup]) -> Result<Vec<modgroup::GroupJob>> + 'a;

/// The group jobs of a build: `prepare` (which reads the lock and fetches
/// the externals) runs only when the device layer names groups.
pub fn vendor_group_jobs(
    index: Option<&VendorIndex>,
    groups: &[ResolvedGroup],
    prepare: &mut PrepareGroups,
) -> Result<Vec<modgroup::GroupJob>> {
    match index {
        Some(index) if !groups.is_empty() => prepare(index, groups),
        _ => Ok(Vec::new()),
    }
}

/// The profile a build of `name` uses, its device merge, and the vendor
/// index when it was loaded. A profile with `device` is merged with the
/// device layers here, and that merge compares feature IDs (aliases
/// resolved), so the vendor index is loaded first and returned for
/// [`resolve_features`] to reuse. The keys that plugins register are
/// checked here against the plugins of the project and of the indexed
/// vendor ([`crate::plugin::keys::check_profile`]). A profile without
/// `device` and without such keys does not touch the vendor source here
/// and is returned as written.
pub fn build_profile(
    project: &Project,
    name: &str,
    load_index: &mut dyn FnMut() -> Result<VendorIndex>,
) -> Result<(Profile, Option<ResolvedDevice>, Option<VendorIndex>)> {
    if project.profile(name)?.device.is_none() {
        let (mut profile, device) = project.effective_profile(name, &names_as_written)?;
        if !profile.writes_plugin_keys() {
            return Ok((profile, device, None));
        }
        let index = load_index()?;
        crate::plugin::keys::check_profile(project, &mut profile, &index)?;
        return Ok((profile, device, Some(index)));
    }
    let index = load_index()?;
    let (mut profile, device) = project.effective_profile(name, &|n| index.ids_of(n))?;
    crate::plugin::keys::check_profile(project, &mut profile, &index)?;
    Ok((profile, device, Some(index)))
}

struct StagedFeatures {
    job: FeatureJob,
    /// The record of each staged repository, lunar's first; none when
    /// nothing was staged.
    vendors: Vec<vendor::RepoRecord>,
    records: Vec<FeatureRecord>,
    /// Name-resolution and relation warnings retained in the build record.
    warnings: Vec<String>,
    private: Vec<release::PrivateFeature>,
    /// The plugins of the staged vendor, read as it was staged.
    plugins: Vec<crate::config::trust::TrustUse>,
    /// The `record` of each configure hook that gave one, by plugin.
    plugin_records: PluginRecords,
}

/// `index` is the vendor index [`build_profile`] already loaded, if any.
#[expect(
    clippy::too_many_arguments,
    reason = "staging needs the profile, the source and every vendor input of one build"
)]
fn stage_features(
    env: &BuildEnv,
    profile: &Profile,
    source: &Source,
    profile_config: &[Fragment],
    build_id: &str,
    product: &str,
    tree_generation: Option<u32>,
    vendor_input: &VendorInput,
    mut index: Option<VendorIndex>,
    groups: &embed::ModuleGroups,
    prepared: Prepared,
) -> Result<StagedFeatures> {
    let macros = feature::Macros::new(
        source,
        profile.effective_flavor(source),
        tree_generation,
        product,
    )?;
    let work_relative = Path::new("work").join(build_id);
    let unsafe_keys = profile.checked_keys()?.unsafe_keys.clone();
    let mut hooks = BuildHooks::of_project(env.project, env.home);
    let mut kept_index = None;
    let resolved = resolve_features_with(
        profile,
        source,
        profile_config,
        env.project.config.general.generate_modinfo,
        groups,
        &mut hooks,
        &mut || {
            let loaded = match index.take() {
                Some(index) => index,
                None => vendor::derivation_index(env.project, env.home, vendor_input)?,
            };
            kept_index = Some(loaded.clone());
            Ok(loaded)
        },
        &mut |index, names| {
            vendor::stage(
                env.project,
                env.home,
                vendor_input,
                index,
                names,
                &env.home.join(work_relative.join("vendor"))?,
            )
        },
    )?;
    let (
        view,
        records,
        planned,
        not_loaded,
        plugin_records,
        providers,
        mut warnings,
        menu,
        private,
        inactive,
    ) = match resolved {
        Some(resolved) => {
            for warning in &resolved.warnings {
                levels::report(warning);
            }
            for repo in &resolved.records {
                staging_status(&repo.id, &repo.record);
            }
            (
                resolved.view,
                resolved.records,
                resolved.planned,
                resolved.not_loaded,
                resolved.plugin_records,
                resolved.providers,
                resolved.warnings,
                resolved.menu,
                resolved.private,
                resolved.inactive,
            )
        }
        None => (
            staged::StagedView::single(env.home.join(work_relative.join("vendor"))?, Vec::new()),
            Vec::new(),
            Vec::new(),
            ModulesNotLoaded::default(),
            BTreeMap::new(),
            Providers::new(),
            Vec::new(),
            feature::Menu::default(),
            Vec::new(),
            std::collections::BTreeSet::new(),
        ),
    };
    for key in &unsafe_keys {
        progress::warn(&key.warning());
    }
    let acted = acted_plugins(hooks.ran(), profile.checked_keys()?);
    let patches = feature::patch_queue(&planned, &view, source, profile, &env.project.root)?;
    let targets: Vec<String> = embed_targets(&planned)
        .iter()
        .map(|f| f.spec.name.clone())
        .collect();
    // The scan plugin is checked now, before anything is built.
    let scan = match &kept_index {
        Some(kept) => Some(std::sync::Arc::new(crate::kmi::scan::ScanJob::new(
            env.project,
            env.home,
            kept,
            planned.iter().map(|f| f.spec.name.as_str()),
        )?)),
        None => None,
    };
    let embed = match kept_index {
        Some(kept) if !targets.is_empty() || !prepared.jobs.is_empty() => {
            let hooks = hooks
                .into_embed(&kept)?
                .ok_or_else(|| anyhow!("the embed stage needs the build's hook plugins"))?;
            let group_vendors = groups.hook_groups(&kept);
            Some(std::sync::Arc::new(embed::EmbedJob {
                groups: prepared
                    .jobs
                    .into_iter()
                    .map(|job| {
                        let vendor = group_vendors
                            .iter()
                            .find(|g| g.id == job.dir)
                            .map(|g| g.vendor.clone())
                            .unwrap_or_else(|| kept.vendor_of(&job.dir).to_string());
                        (job, vendor)
                    })
                    .collect(),
                index: kept,
                hooks,
                keys: profile.checked_keys()?.clone(),
                build: lunar_plugin_api::HookBuild {
                    profile: Some(profile.name.clone()),
                    branch: source.kmi.branch.clone(),
                    device: profile.device.clone(),
                    sets: groups.sets.clone(),
                },
                targets,
                sets: prepared.sets,
            }))
        }
        _ => None,
    };
    let feature_records = feature::feature_records(&planned, &inactive, &view);
    // The plugins of the repositories just staged, read now: the build
    // that follows can take long, and edits of a working tree meanwhile
    // must not change what its record says. The lock is the one the
    // command read for its vendor sources.
    let no_lock = crate::config::lock::Lock::default();
    let (plugins, plugin_warnings) = plugin_inputs(
        env.project,
        &env.home.tmp_dir()?,
        vendor_input.lock(env.project).unwrap_or(&no_lock),
        &records,
        &acted,
    );
    for warning in &plugin_warnings {
        levels::report(warning);
    }
    warnings.extend(plugin_warnings);
    Ok(StagedFeatures {
        job: FeatureJob {
            view,
            menu,
            planned,
            macros,
            patches,
            unsafe_keys,
            not_loaded,
            providers,
            embed,
            stock: None,
            bless: None,
            bless_command: String::new(),
            scan,
        },
        vendors: records,
        records: feature_records,
        warnings,
        private,
        plugins,
        plugin_records,
    })
}

/// The progress line of staging the repository with features `id`, as
/// `record` says it was read.
fn staging_status(id: &str, record: &VendorRecord) {
    let what = if id == crate::config::LUNAR_VENDOR {
        "vendor".to_string()
    } else {
        format!("vendor {id}")
    };
    match &record.commit {
        Some(commit) => progress::status(Verb::Staging, &format!("{what} at {commit}")),
        None => progress::status(
            Verb::Staging,
            &format!(
                "{what} from the working tree {} (dirty)",
                record.path.as_deref().unwrap_or("?")
            ),
        ),
    }
}

/// The plugins that acted on a build, as `(name, from)`, each once: those
/// whose hooks ran (`ran`), then those whose keys a layer of the profile
/// wrote (`keys`: the SoC, OEM and board layers and every profile of the
/// chain), whether or not the build selects a feature.
fn acted_plugins(
    ran: &[(String, String)],
    keys: &crate::plugin::keys::CheckedKeys,
) -> Vec<(String, String)> {
    let mut acted = ran.to_vec();
    for value in &keys.values {
        let pair = (value.plugin.clone(), value.from.clone());
        if !acted.contains(&pair) {
            acted.push(pair);
        }
    }
    acted
}

/// The plugins that `trust` of build.json records for a build: those of
/// the repositories with features it staged (`records`; none when it
/// staged none), each under its own repository, read now
/// ([`crate::plugin::vendor::staged_uses`]), and those of the vendors
/// without features that acted on it (`acted`), with their vendors' rows
/// ([`crate::plugin::vendor::acting_uses`]), also when it selects no
/// feature and stages no vendor; `lock` is the command's snapshot. A
/// warning for each plugin that cannot be read.
fn plugin_inputs(
    project: &Project,
    tmp: &Path,
    lock: &crate::config::lock::Lock,
    records: &[vendor::RepoRecord],
    acted: &[(String, String)],
) -> (Vec<crate::config::trust::TrustUse>, Vec<String>) {
    let (mut plugins, warnings) = crate::plugin::vendor::staged_uses(project, lock, records);
    plugins.extend(crate::plugin::vendor::acting_uses(
        project, tmp, lock, acted,
    ));
    (plugins, warnings)
}

/// The lunar-built groups of a build, prepared, and its module sets, read
/// ([`embed::build_time_checks`]).
#[derive(Default)]
struct Prepared {
    jobs: Vec<modgroup::GroupJob>,
    sets: Vec<crate::device::verify::LoadedSet>,
}

/// Whether the locked catalog knows a module set.
type KnownSet = Box<dyn Fn(&str) -> bool>;

/// Loads [`KnownSet`] when it is needed.
type KnownSets<'a> = dyn FnMut() -> Result<KnownSet> + 'a;

impl Prepared {
    /// The prepared groups `jobs` with the module sets `sets` of the
    /// build, before any msm or DDK work: with groups, the build-time
    /// checks pass and every set is read; the first error stops the build.
    /// Only sets read here reach the group build.
    fn check(
        home: &Home,
        source: &Source,
        jobs: Vec<modgroup::GroupJob>,
        sets: &[String],
        known: &mut KnownSets,
    ) -> Result<Prepared> {
        if jobs.is_empty() {
            return Ok(Prepared::default());
        }
        let known = known()?;
        let sets = embed::build_time_checks(
            home,
            &source.kmi.branch,
            source.flavor.as_str(),
            &jobs,
            sets,
            &*known,
        )?;
        Ok(Prepared { jobs, sets })
    }
}

pub use release::ReleaseChoice;

/// The stock module set of the merged stock file of `device`, when it is
/// installed in `home`; the features' `[stock] uses` read their symbol
/// versions from it.
fn stock_set(
    home: &Home,
    device: Option<&ResolvedDevice>,
) -> Result<Option<stock_symbols::StockSet>> {
    let Some(device) = device else {
        return Ok(None);
    };
    let snapshot = crate::device::boot::StockSnapshot::load(home, device);
    let (Some(name), Ok(_)) = (&snapshot.name, &snapshot.meta) else {
        return Ok(None);
    };
    Ok(Some(stock_symbols::StockSet {
        name: name.clone(),
        dir: moduleset::module_set_dir(home, name)?,
        kmi_branch: snapshot.kmi_branch().map(str::to_string),
    }))
}

/// The file of a build's directory that holds what the board layers and the
/// features' `params` add to the stock kernel command line, on one line.
pub const CMDLINE_FILE: &str = "cmdline.txt";

/// What a build of profile `name` adds to the stock kernel command line,
/// as [`added_cmdline`] computes it for the build.
pub fn profile_cmdline(
    project: &Project,
    home: &Home,
    name: &str,
    vendor_input: &VendorInput,
) -> Result<Option<String>> {
    let (profile, device, mut index) = build_profile(project, name, &mut || {
        vendor::derivation_index(project, home, vendor_input)
    })?;
    added_cmdline(
        project,
        home,
        &profile,
        device.as_ref(),
        &mut index,
        vendor_input,
    )
}

/// What a build of `profile` adds to the stock kernel command line: the
/// parameters of the merged command line (`profile show --resolved`) that
/// the stock snapshot does not give with the same value. No build writes
/// them into an image; the build writes them to [`CMDLINE_FILE`]. A
/// parameter `cmdline.txt` cannot hold fails the build before anything is
/// built (`E-BOOT-CMDLINE`). The vendor index is read only when the
/// profile has a device or a value to merge.
fn added_cmdline(
    project: &Project,
    home: &Home,
    profile: &Profile,
    device: Option<&ResolvedDevice>,
    index: &mut Option<VendorIndex>,
    vendor_input: &VendorInput,
) -> Result<Option<String>> {
    if device.is_none() {
        let (cmdline, features) = crate::config::device::profile_layer(profile);
        if cmdline.is_empty() && features.iter().all(|f| f.params.is_empty()) {
            return Ok(None);
        }
    }
    let loaded = match index.take() {
        Some(loaded) => loaded,
        None => vendor::derivation_index(project, home, vendor_input)?,
    };
    let report = match device {
        Some(device) => crate::device::boot::check_merge(&project.devices, home, &loaded, device)?,
        None => crate::device::boot::check_profile(profile, &loaded)?,
    };
    *index = Some(loaded);
    crate::device::boot::image_line(&report.added).map_err(|problems| {
        ConfigError::many(problems)
            .with_code(codes::E_BOOT_CMDLINE)
            .with_hint("write the value without these characters, or leave the parameter out of the board file or profile")
            .with_next(format!("lunar profile show {} --resolved", profile.name))
            .into()
    })
}

/// The release gate before anything is fetched or rendered: the features
/// that the profile and its device layers name. The planned features are
/// checked again after staging.
fn gate_named_features(
    target: &release::Target,
    index: &VendorIndex,
    profile: &Profile,
) -> Result<()> {
    let (refs, _) = resolve_refs(index, &profile.features)?;
    release::gate(
        target,
        index,
        refs.iter().map(|r| r.name.as_str()),
        &profile.name,
    )
}

/// The vendor working trees that `lunar build --bless` writes, by
/// repository: each tree given with `--vendor-dir`, which must be the top
/// of a git working tree. `None` without `bless`; at least one tree is
/// needed. A golden of a repository without a tree is refused when it
/// would change ([`pipeline::kernel_types`]).
fn bless_roots(bless: bool, vendor_input: &VendorInput) -> Result<Option<feature::BlessRoots>> {
    if !bless {
        return Ok(None);
    }
    if vendor_input.is_locked() {
        return Err(ConfigError::new(
            "lunar build --bless writes the kernel types goldens into the vendor working tree, and this build reads the locked vendor commit",
        )
        .with_code("vendor.directory_invalid")
        .with_hint("pass --vendor-dir with a git clone of the vendor repository")
        .with_next("lunar vendor show")
        .into());
    }
    let mut roots = feature::BlessRoots::new();
    for (id, dir) in vendor_input.trees() {
        bless::require_work_tree(dir, "lunar build --bless")?;
        roots.insert(id.to_string(), dir.to_path_buf());
    }
    Ok(Some(roots))
}

/// The command that blesses the kernel types of a build of `profile` from
/// `vendor_input`: with every working tree it reads, lunar's without an
/// ID and each other one as `--vendor-dir <id>=<dir>`, lunar first, then
/// the others in entry ID order (that of the project index).
fn bless_command(
    profile: &str,
    vendor_input: &VendorInput,
    config: &crate::config::ProjectConfig,
) -> String {
    if vendor_input.is_locked() {
        return format!(
            "{} --vendor-dir <vendor working tree>",
            lunar_command(&["build", profile, "--bless"])
        );
    }
    let mut words = vec![
        "build".to_string(),
        profile.to_string(),
        "--bless".to_string(),
    ];
    let lunar = vendor_input
        .lunar()
        .into_iter()
        .map(|dir| dir.display().to_string());
    let mut others: Vec<_> = vendor_input
        .trees()
        .filter(|(id, _)| *id != crate::config::LUNAR_VENDOR)
        .collect();
    others.sort_by_key(|(id, _)| config.written_rank(id));
    let others = others
        .into_iter()
        .map(|(id, dir)| format!("{id}={}", dir.display()));
    for tree in lunar.chain(others) {
        words.push("--vendor-dir".to_string());
        words.push(tree);
    }
    lunar_command(&words)
}

pub fn build(
    env: &BuildEnv,
    profile_name: &str,
    choice: ReleaseChoice,
    options: Options,
    vendor_input: &VendorInput,
) -> Result<BuildOutcome> {
    let project = env.project;
    // `lunar build --bless` writes into the vendor working tree; check it before anything.
    let bless_roots = bless_roots(options.bless, vendor_input)?;
    let target = release::Target::resolve(&project.config.release, choice, profile_name)?;
    release::check_tool(&target, &crate::tool::current())?;
    release::check_toolchain(&target, env.toolchain)?;
    // Everything that needs no toolchain, kernel source or compiler fails
    // here, before anything is fetched.
    let preflight = preflight::run(project, env.home, profile_name, vendor_input)?;
    let preflight_lines = preflight.report_lines();
    for line in &preflight_lines {
        levels::report(line);
    }
    let stock_status = preflight.stock.clone();
    let preflight_suppressed = preflight.suppressed.clone();
    // A local module set is named so even when its checks ran only partly.
    if let Some(note) = stock_status.local_note() {
        progress::note(&note);
    }
    let channel = target.channel();
    let (profile, device, mut index) = build_profile(project, profile_name, &mut || {
        vendor::derivation_index(env.project, env.home, vendor_input)
    })?;
    let profile = &profile;
    let cmdline = added_cmdline(
        project,
        env.home,
        profile,
        device.as_ref(),
        &mut index,
        vendor_input,
    )?;
    if target.external() && !profile.features.is_empty() {
        let loaded = match index.take() {
            Some(loaded) => loaded,
            None => vendor::derivation_index(env.project, env.home, vendor_input)?,
        };
        gate_named_features(&target, &loaded, profile)?;
        index = Some(loaded);
    }
    if let Some(device) = &device {
        progress::status(
            Verb::Planning,
            &format!(
                "device {} (branch {}): {} features from the device layers and the profile",
                device.device,
                device.branch,
                device.features.len()
            ),
        );
        for warning in &device.warnings {
            levels::report(warning);
        }
    }
    let source = project.source(&profile.source)?;
    progress::stage(Verb::Fetching);
    let toolchains = toolchain_set(project, env.home, source, env.toolchain, env.fetcher)?;
    // Vendor module groups only come from a device layer, so a profile
    // without a device never reads or fetches an external.
    let module_groups = embed::ModuleGroups::of(device.as_ref());
    let vendor_groups = vendor_group_jobs(
        index.as_ref(),
        &module_groups.groups,
        &mut |index, groups| {
            let clang = toolchains
                .group_clang()
                .ok_or_else(|| anyhow!("no locked clang for the module groups"))?;
            modgroup::prepare(
                env.home,
                project,
                &Lock::load(&project.root)?,
                index,
                groups,
                &clang,
                options.until.is_none(),
            )
        },
    )?;
    // Before any msm or DDK work: the module sets are installed and read,
    // and the groups fit the branch and one another.
    let prepared = Prepared::check(
        env.home,
        source,
        vendor_groups,
        &module_groups.sets,
        &mut || {
            let lock = Lock::load(&project.root)?;
            let catalog =
                crate::device::data::Catalog::load(env.home, &project.config.device_data, &lock)?;
            Ok(Box::new(move |set: &str| catalog.find(set).is_some()))
        },
    )?;
    let ak3 = match profile.ak3() {
        Some(ak3_profile) if options.until.is_none() => {
            package::check_image(ak3_profile.image)?;
            Some(ak3::ensure(
                env.home,
                &project.root,
                &project.config.ak3,
                env.fetcher,
            )?)
        }
        _ => None,
    };
    let requested_tag = (profile.tag != "latest").then_some(profile.tag.as_str());
    let resolved = ensure_source(env, source, requested_tag)?;

    let baseline_dir = env
        .home
        .join(baseline_relative(&resolved.tag, &toolchains.hash))?;
    let built_baseline = match baseline_state(&baseline_dir, &source.build.make_vars)? {
        _ if options.until.is_some() => None,
        BaselineState::Current => None,
        BaselineState::Missing => {
            progress::note(&format!(
                "no KMI baseline for {} with this toolchain; building it first",
                resolved.tag
            ));
            Some(baseline(env, source, Some(&resolved.tag), false, options)?)
        }
        BaselineState::Stale => Some(baseline(env, source, Some(&resolved.tag), false, options)?),
    };
    // A current baseline without a symvers file fails the KMI check: say so
    // before the build, not after it.
    if options.until.is_none() && built_baseline.is_none() {
        require_baseline(
            &baseline_dir,
            &source.id,
            &resolved.tag,
            invocation_or(|| lunar_command(&["build", &profile.name])),
        )?;
    }

    let (repo_sha, _) = repo_state(env);
    let today = Date::today_utc();
    let product = match target {
        release::Target::Version(version) => version,
        release::Target::Channel(_) => ProductVersion::Nightly(today),
    };
    let rendered = match channel {
        Some(channel) => Some(release::render(&release::RenderInput {
            project_release: &project.config.release,
            home: env.home,
            fetcher: env.fetcher,
            profile,
            source,
            channel,
            date: today,
            commit: repo_sha.as_deref(),
            day_number: choice.day_number(),
        })?),
        None => None,
    };
    let channel_record = channel
        .zip(rendered.as_ref())
        .map(|(c, r)| release::ChannelRecord::new(c, r));
    // A channel build's version (LUNAR_PRODUCT_VERSION, so
    // /sys/kernel/lunar/version, and `version` in build.json) is its
    // rendered template; the build id and the package name keep the
    // product version.
    let version_text = rendered
        .as_ref()
        .map_or_else(|| product.to_string(), |r| r.text.clone());
    let bare = bare_repo(env.home, source)?;
    let makefile = if source.layout.kernel_dir == "." {
        "Makefile".to_string()
    } else {
        format!("{}/Makefile", source.layout.kernel_dir)
    };
    let makefile_text = git_show(
        env.home,
        &bare,
        &["show", &format!("{}:{makefile}", resolved.commit)],
    )?;
    let kernel_version = kernel_version_from_makefile(&makefile_text)
        .context("cannot read the kernel version from the source Makefile")?;
    let tree = source::load_tree(env.home, &source.id, requested_tag)?;
    let uname = version::compute_uname(&UnameRequest {
        profile,
        source,
        name: profile.release_name(&project.config.release),
        version: product,
        kernel_version: Some(&kernel_version),
        build_sha: repo_sha.as_deref(),
        tree_generation: tree.as_ref().and_then(|t| t.kmi_generation),
        channel: rendered.as_ref().map(|r| r.text.as_str()),
    })
    .map_err(|err| version::hint_missing_sha(err, version::BUILD_SHA_HINT))?;
    let mut fragments = profile_fragments(project, profile, &uname.config)?;

    // A profile under a subdirectory of `profiles/` names its file with `/`;
    // `+` is not allowed in profile names, so `a/b` and `a-b` stay apart.
    let build_id = format!(
        "{}-{}-{}",
        profile.name.replace('/', "+"),
        product,
        UtcTime::now().compact()
    );
    progress::stage(Verb::Staging);
    let staged = stage_features(
        env,
        profile,
        source,
        &fragments,
        &build_id,
        &version_text,
        tree.as_ref().and_then(|t| t.kmi_generation),
        vendor_input,
        index,
        &module_groups,
        prepared,
    );
    let staged = staged.and_then(|staged| {
        release::check_external(&target, &staged.private, &profile.name)?;
        let overrides = feature::crc_overrides(&staged.records)?;
        Ok((staged, overrides))
    });
    let (staged, crc_overrides) = match staged {
        Ok(staged) => staged,
        Err(err) => {
            let _ = env.home.remove_tree(Path::new("work").join(&build_id));
            return Err(err);
        }
    };
    let StagedFeatures {
        job: mut feature_job,
        vendors: vendor_records,
        records: feature_records,
        warnings: staged_warnings,
        plugins: vendor_plugins,
        mut plugin_records,
        ..
    } = staged;
    let scan_job = feature_job.scan.clone();
    feature_job.stock = stock_set(env.home, device.as_ref())?;
    feature_job.bless_command = bless_command(&profile.name, vendor_input, &project.config);
    feature_job.bless = bless_roots;
    // Keep device-merge warnings, name-resolution warnings, and W-OFF/W-DEP
    // planning warnings together in build.json.
    let resolve_warnings: Vec<String> = device
        .iter()
        .flat_map(|d| d.warnings.iter().cloned())
        .chain(staged_warnings)
        .chain(preflight_lines)
        .collect();
    if let Some(fragment) = feature::config_fragment(&feature_job.planned, &[]) {
        fragments.insert(1, fragment);
    }
    let not_loaded = feature_job.not_loaded.clone();
    if !not_loaded.is_empty() {
        progress::note(&format!(
            "modules not loaded: {} ({})",
            not_loaded.names.len(),
            not_loaded.names.join(", ")
        ));
    }
    let dist_relative = dist_relative(&build_id);
    let dist = env.home.join(&dist_relative)?;
    if dist.exists() {
        bail!("{} already exists", dist.display());
    }
    env.home.create_dir_all(&dist_relative)?;
    if let Some(line) = &cmdline {
        progress::note(&format!(
            "kernel command line: {CMDLINE_FILE} adds {line} (put it on the command line of the boot image header)"
        ));
        fs::write(dist.join(CMDLINE_FILE), format!("{line}\n"))
            .with_context(|| format!("cannot write {CMDLINE_FILE}"))?;
    }

    let mut make_vars = source.build.make_vars.clone();
    make_vars.extend(uname.make_vars.clone());
    let job = Job {
        id: build_id.clone(),
        rerun: vec![invocation_or(|| lunar_command(&["build", &profile.name]))],
        source,
        tag: resolved.tag.clone(),
        commit: resolved.commit.clone(),
        source_date_epoch: resolved.epoch,
        timestamp: UtcTime::from_epoch(resolved.epoch).kernel_timestamp(),
        release_name: profile.release_name(&project.config.release).to_string(),
        toolchains: toolchains.paths.clone(),
        make_vars,
        targets: profile
            .targets
            .clone()
            .unwrap_or_else(|| source.build.targets.clone()),
        fragments,
        remove_protected: project.config.policy.remove_protected_exports,
        jobs: options.jobs,
        keep_work: options.keep_work,
        ccache: ccache_setup(env.home, &project.config.ccache, source, &toolchains.hash)?,
        out_dir: dist.clone(),
        collect_image: true,
        kmi_files: kmi_files(source, true),
        expected_release: uname.release.clone(),
        features: Some(feature_job),
        until_configure: options.until == Some(Until::Configure),
        progress_key: profile.name.replace('/', "+"),
    };
    let unsafe_keys = job
        .features
        .as_ref()
        .map(|f| f.unsafe_keys.clone())
        .unwrap_or_default();
    let output = pipeline::run(&env.pipeline(), &job)
        .with_context(|| format!("build {build_id} failed; logs are in {}", dist.display()))?;
    add_scan_record(scan_job.as_deref(), &vendor_records, &mut plugin_records)?;
    let blessed = options.bless.then(|| output.blessed.clone());
    // The Image now carries the uname: a later build must not reuse its
    // weekly count. A failed build above has not taken one.
    let count_warning = rendered
        .as_ref()
        .and_then(|r| release::record_after_build(env.home, r, options.until.is_none()));
    if let Some(warning) = &count_warning {
        progress::warn(warning);
    }
    if options.until.is_some() {
        progress::skip_stage(Verb::Checking);
        progress::skip_stage(Verb::Packaging);
        let mut record = profile_record(
            env,
            &job,
            &toolchains,
            output,
            None,
            options,
            ProfileFields {
                profile: profile.name.clone(),
                version: version_text.clone(),
                package_version: product.to_string(),
                uname_suffix: uname.suffix.clone(),
                channel: channel_record.clone(),
                vendors: vendor_records,
                features: feature_records,
                not_loaded: not_loaded.clone(),
                plugin_records: plugin_records.clone(),
                cmdline,
                unsafe_keys: unsafe_keys.clone(),
                warnings: resolve_warnings,
                suppressed: preflight_suppressed.clone(),
                stock: stock_status,
                plugins: vendor_plugins,
            },
        );
        record.until = options.until;
        fs::write(
            dist.join(BUILD_FILE),
            serde_json::to_string_pretty(&record)?,
        )
        .context("cannot write build.json")?;
        return Ok(BuildOutcome {
            dist,
            record,
            blessed,
            kmi: None,
            baseline: None,
        });
    }
    let built_modules: Vec<String> = output.modules.iter().map(|m| m.name.clone()).collect();
    // The findings of the module builds at error level (E-STOCK-SYMBOL)
    // fail the KMI check, as the binds' do.
    let module_errors: Vec<String> = output
        .warnings
        .iter()
        .filter(|w| diagnostic_level(w) == problem::Level::Error)
        .cloned()
        .collect();
    progress::stage(Verb::Checking);
    not_loaded
        .check_modules(&built_modules)
        .with_context(|| format!("build {build_id} failed; logs are in {}", dist.display()))?;
    let mut report = progress::step(Verb::Checking, "KMI", |_| {
        kmi::check_dir(
            &dist,
            Some(&baseline_dir),
            &source.kmi.stg,
            &source.kmi.symbol_lists,
            &crc_overrides,
        )
        .default_code(kmi_check_details(&dist, &job.rerun))
    })?;
    report.add_findings(module_errors);
    binds::add_to(
        &mut report,
        binds::check(&dist, &feature_records, &output.modules),
    );
    // A baseline built for this build checks its own KMI, and its failure
    // fails the build too.
    if !report.passed
        || built_baseline
            .as_ref()
            .is_some_and(BaselineOutcome::kmi_failed)
    {
        progress::end_stage(Verb::Checking, false);
    }
    kmi::write_report(&dist, &report)?;
    let bind_warnings = report.warnings.clone();
    let bind_suppressed = report.suppressed.clone();
    let mut record = profile_record(
        env,
        &job,
        &toolchains,
        output,
        Some(KmiSummary::of(&report)),
        options,
        ProfileFields {
            profile: profile.name.clone(),
            version: version_text,
            package_version: product.to_string(),
            uname_suffix: uname.suffix.clone(),
            channel: channel_record,
            vendors: vendor_records,
            features: feature_records,
            not_loaded,
            plugin_records,
            cmdline,
            unsafe_keys,
            // The weekly count's warning stays ahead of the profile's.
            warnings: count_warning.into_iter().chain(resolve_warnings).collect(),
            suppressed: preflight_suppressed,
            stock: stock_status,
            plugins: vendor_plugins,
        },
    );
    record.warnings.extend(bind_warnings);
    levels::add_suppressed(&mut record.suppressed, &bind_suppressed);
    fs::write(
        dist.join(BUILD_FILE),
        serde_json::to_string_pretty(&record)?,
    )
    .context("cannot write build.json")?;
    if let Some(installed) = &ak3 {
        if report.passed {
            progress::stage(Verb::Packaging);
            let packaged = progress::step(Verb::Packaging, "AnyKernel3 zip", |_| {
                package::package(project, env.home, &build_id, installed, false)
            })
                .with_context(|| {
                    format!(
                        "build {build_id} succeeded but packaging failed; fix the problem and run `lunar package {build_id}`"
                    )
                })?;
            record.package = Some(packaged);
        } else {
            progress::skip_stage(Verb::Packaging);
            record
                .warnings
                .push("no package was created because the KMI check failed".to_string());
            fs::write(
                dist.join(BUILD_FILE),
                serde_json::to_string_pretty(&record)?,
            )
            .context("cannot write build.json")?;
        }
    } else {
        progress::skip_stage(Verb::Packaging);
    }
    Ok(BuildOutcome {
        dist,
        record,
        blessed,
        kmi: Some(report),
        baseline: built_baseline,
    })
}

#[derive(Debug, Clone)]
pub struct KmiCheckOutcome {
    pub dist: PathBuf,
    pub baseline_dir: PathBuf,
    pub report: KmiReport,
}

/// `kmi.check_failed` for a KMI check of `dir` that did not finish; `rerun`
/// builds `dir` again (`lunar build --help` when empty).
fn kmi_check_details(dir: &Path, rerun: &[String]) -> ErrorDetails {
    let mut details = ErrorDetails::new("kmi.check_failed")
        .at(dir.display().to_string())
        .hint("check that the build has readable symbol files and rebuild it if needed");
    if rerun.is_empty() {
        details = details.next("lunar build --help");
    }
    details.next.extend_from_slice(rerun);
    details
}

/// `lunar baseline <source> --tag <tag>` with this run's project and home,
/// and `--force` to build a current baseline again; quoted for a shell.
fn baseline_command(source: &str, tag: &str, force: bool) -> String {
    let mut argv = vec!["baseline".to_string(), source.to_string()];
    // A tag that starts with `-` would be read as an option.
    if tag.starts_with('-') {
        argv.push(format!("--tag={tag}"));
    } else {
        argv.extend(["--tag".to_string(), tag.to_string()]);
    }
    if force {
        argv.push("--force".to_string());
    }
    lunar_command(&argv)
}

/// `baseline.not_found` unless `dir` is a baseline with a symvers file;
/// its `next` builds the baseline, then runs `then`.
fn require_baseline(dir: &Path, source: &str, tag: &str, then: String) -> Result<()> {
    let exists = dir.is_dir();
    if exists && kmi::find_symvers(dir).is_some() {
        return Ok(());
    }
    // A baseline whose build.json is current is not built again without
    // --force.
    let build = baseline_command(source, tag, exists);
    let (problem, hint) = if exists {
        (
            "has no symvers file".to_string(),
            "build the stock kernel baseline for this source and tag again",
        )
    } else {
        (
            format!("does not exist; run `{build}`"),
            "build the stock kernel baseline for this source and tag",
        )
    };
    Err(anyhow!("baseline {} {problem}", dir.display()).coded(
        ErrorDetails::new("baseline.not_found")
            .hint(hint)
            .next(build)
            .next(then),
    ))
}

/// `baseline.not_found` unless `dir`, given with `--baseline`, has a
/// symvers file; its `next` checks `build_id` against the managed baseline.
fn require_given_baseline(dir: &Path, build_id: &str) -> Result<()> {
    if kmi::find_symvers(dir).is_some() {
        return Ok(());
    }
    let problem = if dir.is_dir() {
        "has no symvers file"
    } else {
        "does not exist"
    };
    Err(anyhow!("baseline {} {problem}", dir.display()).coded(
        ErrorDetails::new("baseline.not_found")
            .hint("pass --baseline a directory with a symvers file, or leave it out to use the managed baseline")
            .next(lunar_command(&["kmi", "check", build_id])),
    ))
}

pub fn kmi_check(
    project: &Project,
    home: &Home,
    build_id: &str,
    baseline: Option<&Path>,
) -> Result<KmiCheckOutcome> {
    let dist = home.join(dist_relative(build_id))?;
    let text = fs::read_to_string(dist.join(BUILD_FILE))
        .with_context(|| {
            format!(
                "cannot read {}; is {build_id} a finished build in {}?",
                dist.join(BUILD_FILE).display(),
                home.root().join("dist").display()
            )
        })
        .coded(
            ErrorDetails::new("build.not_found")
                .hint("pass the id of a finished build with a readable build.json")
                .next("lunar build --help"),
        )?;
    let record: serde_json::Value =
        serde_json::from_str(&text).context("cannot parse build.json")?;
    let field = |name: &str| {
        record[name]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("build.json has no {name}"))
    };
    let source = project.source(&field("source")?)?;
    let baseline_dir = match baseline {
        Some(dir) => std::path::absolute(dir)?,
        None => home.join(baseline_relative(&field("tag")?, &field("toolchain_hash")?))?,
    };
    match baseline {
        Some(_) => require_given_baseline(&baseline_dir, build_id)?,
        None => require_baseline(
            &baseline_dir,
            &source.id,
            &field("tag")?,
            invocation_or(|| lunar_command(&["kmi", "check", build_id])),
        )?,
    }
    let features: Vec<feature::FeatureRecord> = match record.get("features") {
        Some(value) => serde_json::from_value(value.clone())
            .context("cannot parse the features of build.json")?,
        None => Vec::new(),
    };
    let mut report = kmi::check_dir(
        &dist,
        Some(&baseline_dir),
        &source.kmi.stg,
        &source.kmi.symbol_lists,
        &feature::crc_overrides(&features)?,
    )
    .default_code(kmi_check_details(
        &dist,
        // Only a profile of this project goes into the command: build.json
        // is not trusted to hold a plain name.
        &record["profile"]
            .as_str()
            .filter(|name| project.profile(name).is_ok())
            .map(|name| vec![lunar_command(&["build", name])])
            .unwrap_or_default(),
    ))?;
    // The module builds' findings at error level (E-STOCK-SYMBOL) are in
    // the record's warnings: they fail the recheck as they failed the build.
    report.add_findings(
        record["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .filter(|w| diagnostic_level(w) == problem::Level::Error)
            .map(str::to_string),
    );
    binds::add_to(
        &mut report,
        binds::check_record(&dist, &features, record.get("modules")),
    );
    kmi::write_report(&dist, &report)?;
    Ok(KmiCheckOutcome {
        dist,
        baseline_dir,
        report,
    })
}

#[cfg(test)]
mod tests {
    fn fixture_project() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
    }

    const BLOCKLIST: &str = "core/blocklist";
    const SWAP: &str = "core/module_swap";
    use super::*;

    #[test]
    fn bless_needs_the_top_of_a_vendor_working_tree() {
        assert_eq!(bless_roots(false, &VendorInput::locked()).unwrap(), None);
        let err = bless_roots(true, &VendorInput::locked()).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "vendor.directory_invalid"
        );
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/bless-root");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        let err = bless_roots(true, &VendorInput::dir(dir.join("sub"))).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "vendor.directory_invalid"
        );
        assert!(format!("{err:#}").contains("lunar build --bless writes the goldens"));
        assert_eq!(
            bless_roots(true, &VendorInput::dir(dir.clone())).unwrap(),
            Some(feature::BlessRoots::from([(
                "lunar".to_string(),
                dir.clone()
            )]))
        );
        // Each tree must be the top of a working tree, and a tree of
        // another repository alone is enough.
        let input = VendorInput::dir(dir.clone()).with_tree("acme", dir.join("sub"));
        assert!(bless_roots(true, &input).is_err());
        let input = VendorInput::locked().with_tree("acme", dir.clone());
        assert_eq!(
            bless_roots(true, &input).unwrap(),
            Some(feature::BlessRoots::from([(
                "acme".to_string(),
                dir.clone()
            )]))
        );
    }

    #[test]
    fn the_bless_command_carries_every_working_tree() {
        // lunar.toml writes zeta before acme.
        let mut config = Project::load(&fixture_project()).unwrap().config;
        let lunar = config.lunar_vendor().clone();
        for id in ["acme", "zeta"] {
            let mut entry = lunar.clone();
            entry.id = id.to_string();
            config.vendors.insert(0, entry);
        }
        assert!(
            bless_command("p", &VendorInput::locked(), &config)
                .ends_with("--bless --vendor-dir <vendor working tree>")
        );
        let input = VendorInput::dir("/work/lunar")
            .with_tree("acme", "/work/acme")
            .with_tree("zeta", "/work/zeta");
        let command = bless_command("p", &input, &config);
        assert!(
            command.contains(
                "build p --bless --vendor-dir /work/lunar --vendor-dir zeta=/work/zeta --vendor-dir acme=/work/acme"
            ),
            "{command}"
        );
        let input = VendorInput::locked().with_tree("acme", "/work/acme");
        let command = bless_command("p", &input, &config);
        assert!(
            command.contains("build p --bless --vendor-dir acme=/work/acme"),
            "{command}"
        );
    }

    fn provider_record(resolved: &ResolvedFeatures, root: &Path) -> BuildRecord {
        let mut record =
            with_build_parts(resolved, root, |env, job, toolchains, output, options| {
                make_record(
                    env,
                    job,
                    toolchains,
                    output,
                    RecordKind::Profile,
                    None,
                    options,
                )
            });
        record.version = Some("1".to_string());
        record.expect.modules_not_loaded = resolved.not_loaded.clone();
        record
    }

    /// `make` called with a build environment, job, toolchains, job output
    /// and options for the fixture project and `resolved`.
    fn with_build_parts<T>(
        resolved: &ResolvedFeatures,
        root: &Path,
        make: impl FnOnce(&BuildEnv, &Job, &ToolchainSet, pipeline::JobOutput, Options) -> T,
    ) -> T {
        with_build_parts_in(&fixture_project(), resolved, root, make)
    }

    /// [`with_build_parts`] for the project at `project`.
    fn with_build_parts_in<T>(
        project: &Path,
        resolved: &ResolvedFeatures,
        root: &Path,
        make: impl FnOnce(&BuildEnv, &Job, &ToolchainSet, pipeline::JobOutput, Options) -> T,
    ) -> T {
        use crate::infra::remote::FixtureFetcher;
        use crate::infra::runner::HostRunner;
        let project = Project::load(project).unwrap();
        let home = Home::new(root.join("home"));
        let runner = Runner::Host(HostRunner {
            home: home.clone(),
            search_dirs: Vec::new(),
        });
        let fetcher = FixtureFetcher::new();
        let env = BuildEnv {
            project: &project,
            home: &home,
            runner: &runner,
            fetcher: &fetcher,
            toolchain: Origin::Lock,
        };
        let source = source();
        let job = Job {
            id: "renamed".to_string(),
            rerun: vec!["lunar build test".to_string()],
            source: &source,
            tag: "tag".to_string(),
            commit: "commit".to_string(),
            source_date_epoch: 0,
            timestamp: String::new(),
            release_name: "lunar".to_string(),
            toolchains: Vec::new(),
            make_vars: BTreeMap::new(),
            targets: Vec::new(),
            fragments: Vec::new(),
            remove_protected: false,
            jobs: 1,
            keep_work: false,
            ccache: None,
            out_dir: root.join("out"),
            collect_image: true,
            kmi_files: Vec::new(),
            expected_release: None,
            until_configure: false,
            progress_key: "test".to_string(),
            features: Some(FeatureJob {
                view: resolved.view.clone(),
                menu: resolved.menu.clone(),
                planned: resolved.planned.clone(),
                providers: resolved.providers.clone(),
                macros: feature::Macros::new(&source, crate::config::Flavor::Gki, None, "1")
                    .unwrap(),
                patches: Vec::new(),
                unsafe_keys: Vec::new(),
                not_loaded: resolved.not_loaded.clone(),
                embed: None,
                stock: None,
                bless: None,
                bless_command: String::new(),
                scan: None,
            }),
        };
        let output = pipeline::JobOutput {
            phases: Vec::new(),
            jobs_used: 1,
            retries: Vec::new(),
            peak_rss_kb: None,
            cgroup_peak_bytes: None,
            ccache: None,
            image_sha256: String::new(),
            image_bytes: 0,
            kernel_release: "6.1.138-android14-11-lunar-1".to_string(),
            symvers: String::new(),
            symvers_fallback: false,
            deleted_files: Vec::new(),
            extra_files: Vec::new(),
            patches: Vec::new(),
            integration: None,
            modules: Vec::new(),
            assertions: Vec::new(),
            warnings: Vec::new(),
            signing_key: KeyRecord {
                sha256: String::new(),
                generated: false,
                restored: false,
                unchanged_after_build: true,
            },
            total_seconds: 0.0,
            embedded: Vec::new(),
            embed_plugins: BTreeMap::new(),
            module_groups: None,
            blessed: Vec::new(),
        };
        make(
            &env,
            &job,
            &ToolchainSet {
                plans: Vec::new(),
                locked: Vec::new(),
                paths: Vec::new(),
                hash: String::new(),
                system: None,
            },
            output,
            Options {
                jobs: 1,
                keep_work: false,
                until: None,
                bless: false,
            },
        )
    }

    #[test]
    fn both_profile_builds_record_the_stock_status() {
        let root = vendor_dir("stock-record")
            .parent()
            .unwrap()
            .join("stock-record-chain");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        write_v2_feature(&vendor, "x/swap", "");
        let config = profile("features = [\"x/swap\"]");
        let resolved = resolve(&vendor, &config).0.unwrap().unwrap();
        assert_eq!(provider_record(&resolved, &root).stock, None);
        let stock = crate::device::data::StockStatus::unchecked(Some("d-1"), "why");
        // Both builds, the one that stops early and the full one, make
        // their record with profile_record.
        let record = with_build_parts(&resolved, &root, |env, job, toolchains, output, options| {
            profile_record(
                env,
                job,
                toolchains,
                output,
                None,
                options,
                ProfileFields {
                    profile: "p".to_string(),
                    version: "1".to_string(),
                    package_version: "1".to_string(),
                    uname_suffix: "-x".to_string(),
                    channel: None,
                    vendors: Vec::new(),
                    features: Vec::new(),
                    not_loaded: resolved.not_loaded.clone(),
                    plugin_records: BTreeMap::new(),
                    cmdline: None,
                    unsafe_keys: Vec::new(),
                    warnings: vec!["w".to_string()],
                    suppressed: BTreeMap::new(),
                    stock: stock.clone(),
                    plugins: Vec::new(),
                },
            )
        });
        assert_eq!(record.stock.as_ref(), Some(&stock));
        assert_eq!(record.profile.as_deref(), Some("p"));
        assert_eq!(record.warnings.last().map(String::as_str), Some("w"));
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(
            value["stock"],
            serde_json::json!({ "status": "unchecked", "set": "d-1", "reason": "why" })
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_json_has_a_row_for_each_repository_with_features() {
        let root = vendor_dir("repository-rows")
            .parent()
            .unwrap()
            .join("repository-rows-chain");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        write_v2_feature(&vendor, "x/swap", "");
        let config = profile("features = [\"x/swap\"]");
        let resolved = resolve(&vendor, &config).0.unwrap().unwrap();
        let row = |id: &str, commit: Option<&str>, path: Option<&str>| vendor::RepoRecord {
            id: id.to_string(),
            record: VendorRecord {
                repo: format!("git@example.com:{id}.git"),
                commit: commit.map(str::to_string),
                dirty: commit.is_none(),
                path: path.map(str::to_string),
                head: None,
                tag: None,
            },
        };
        // x/swap lies in the namespace of the repository acme.
        let repo = |id: &str, namespace: &str| staged::StagedRepo {
            id: id.to_string(),
            namespace: namespace.to_string(),
            dir: vendor.clone(),
            vendors: Vec::new(),
        };
        let view = staged::StagedView::new(vec![repo("lunar", ""), repo("acme", "x")]);
        let features = feature::feature_records(&resolved.planned, &BTreeSet::new(), &view);
        let record = with_build_parts(&resolved, &root, |env, job, toolchains, output, options| {
            profile_record(
                env,
                job,
                toolchains,
                output,
                None,
                options,
                ProfileFields {
                    profile: "p".to_string(),
                    version: "1".to_string(),
                    package_version: "1".to_string(),
                    uname_suffix: "-x".to_string(),
                    channel: None,
                    vendors: vec![
                        row("lunar", Some("c1"), None),
                        row("acme", None, Some("/work/acme")),
                    ],
                    features,
                    not_loaded: resolved.not_loaded.clone(),
                    plugin_records: BTreeMap::new(),
                    cmdline: None,
                    unsafe_keys: Vec::new(),
                    warnings: Vec::new(),
                    suppressed: BTreeMap::new(),
                    stock: crate::device::data::StockStatus::unchecked(None, "why"),
                    plugins: Vec::new(),
                },
            )
        });
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert!(value.get("vendor").is_none(), "{value}");
        assert_eq!(
            value["vendors"],
            serde_json::json!([
                {
                    "id": "lunar",
                    "repo": "git@example.com:lunar.git",
                    "commit": "c1",
                    "dirty": false,
                    "path": null,
                    "head": null
                },
                {
                    "id": "acme",
                    "repo": "git@example.com:acme.git",
                    "commit": null,
                    "dirty": true,
                    "path": "/work/acme",
                    "head": null
                }
            ])
        );
        assert_eq!(value["features"][0]["name"], "x/swap");
        assert_eq!(value["features"][0]["repository"], "acme");
        // A lunar-only build records lunar's repository for its features.
        let view = staged::StagedView::single(&vendor, Vec::new());
        let records = feature::feature_records(&resolved.planned, &BTreeSet::new(), &view);
        assert_eq!(records[0].repository, "lunar");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_records_the_plugins_of_the_vendor_it_staged_as_staged() {
        use crate::config::lock::{Lock, LockedPlugin};
        use crate::plugin::Permission;
        use crate::plugin::vendor::staged_uses;
        let root = vendor_dir("tree-plugins")
            .parent()
            .unwrap()
            .join("tree-plugins-chain");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        write_v2_feature(&vendor, "x/swap", "");
        // The fixture project, whose lunar.lock locks a vendor plugin.
        let project = root.join("project");
        let copied = std::process::Command::new("cp")
            .arg("-r")
            .arg(fixture_project())
            .arg(&project)
            .status()
            .unwrap();
        assert!(copied.success());
        let mut lock = Lock::load(&project).unwrap();
        let commit = lock.vendor("lunar").unwrap().commit.clone();
        lock.set_plugins(
            "vendor:lunar",
            vec![LockedPlugin {
                name: "locked".to_string(),
                from: "vendor:lunar".to_string(),
                path: "tools/locked".to_string(),
                commit,
                permission: Permission::Network,
                scope: Vec::new(),
                hooks: Vec::new(),
                gates: None,
                inspect: None,
            }],
        );
        fs::write(Lock::path(&project), lock.to_toml().unwrap()).unwrap();
        // A working tree that declares a readable plugin, one without a
        // manifest and one whose manifest is a link to a file outside.
        let tree = root.join("tree");
        for dir in ["tools/probe", "tools/broken", "tools/linked"] {
            fs::create_dir_all(tree.join(dir)).unwrap();
        }
        fs::write(
            tree.join("vendor.toml"),
            "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"tools/probe\", \"tools/broken\", \"tools/linked\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        )
        .unwrap();
        let manifest = |name: &str, permission: &str| {
            format!(
                "name = \"{name}\"\nschema = 1\nversion = \"1\"\npermission = \"{permission}\"\n\n[entry]\nexec = [\"run.sh\"]\n"
            )
        };
        fs::write(
            tree.join("tools/probe/plugin.toml"),
            manifest("probe", "network"),
        )
        .unwrap();
        fs::write(root.join("outside.toml"), manifest("linked", "host")).unwrap();
        std::os::unix::fs::symlink(
            root.join("outside.toml"),
            tree.join("tools/linked/plugin.toml"),
        )
        .unwrap();
        let config = profile("features = [\"x/swap\"]");
        let resolved = resolve(&vendor, &config).0.unwrap().unwrap();
        let fields = |vendor: Option<VendorRecord>, plugins, warnings| ProfileFields {
            profile: "p".to_string(),
            version: "1".to_string(),
            package_version: "1".to_string(),
            uname_suffix: "-x".to_string(),
            channel: None,
            vendors: lunar_rows(vendor),
            features: Vec::new(),
            not_loaded: resolved.not_loaded.clone(),
            plugin_records: BTreeMap::new(),
            cmdline: None,
            unsafe_keys: Vec::new(),
            warnings,
            suppressed: BTreeMap::new(),
            stock: crate::device::data::StockStatus::unchecked(None, "why"),
            plugins,
        };
        let plugins_of =
            |record: &BuildRecord| -> Vec<(String, Option<String>, Option<Permission>)> {
                record
                    .trust
                    .iter()
                    .filter(|u| u.kind == "plugin")
                    .map(|u| (u.from.clone(), u.name.clone(), u.permission))
                    .collect()
            };
        let (locked, tree_record) = with_build_parts_in(
            &project,
            &resolved,
            &root,
            |env, job, toolchains, output, options| {
                // Read as the vendor is staged.
                let lock = Lock::load(&env.project.root).unwrap();
                let staged = |path: Option<&Path>| {
                    lunar_rows(Some(VendorRecord {
                        repo: "r".to_string(),
                        commit: path.is_none().then(|| "c".to_string()),
                        dirty: path.is_some(),
                        path: path.map(|p| p.display().to_string()),
                        head: None,
                        tag: None,
                    }))
                };
                let (from_lock, lock_warnings) = staged_uses(env.project, &lock, &staged(None));
                assert!(lock_warnings.is_empty(), "{lock_warnings:?}");
                let (from_tree, warnings) = staged_uses(env.project, &lock, &staged(Some(&tree)));
                // The tree changes while the build runs: the record does not.
                fs::write(
                    tree.join("tools/probe/plugin.toml"),
                    manifest("probe", "host"),
                )
                .unwrap();
                // A build that stages no vendor records no plugin, though
                // lunar.lock locks one.
                let none = profile_record(
                    env,
                    job,
                    toolchains,
                    output.clone(),
                    None,
                    options,
                    fields(None, Vec::new(), Vec::new()),
                );
                assert_eq!(plugins_of(&none), [], "{:?}", none.trust);
                // Every profile record, a build stopped early's too, carries
                // each unsafe key's warning and the union of their effects.
                let mut forced = fields(None, Vec::new(), Vec::new());
                let mut keys = crate::config::extends::parse(
                    "name = \"p\"\nsource = \"android14-6.1\"\n[unsafe]\nforce_module_load = true\n",
                )
                .unwrap();
                crate::plugin::keys::check_profile_with(
                    &mut keys,
                    &crate::plugin::keys::tests::force_load_registry(),
                )
                .unwrap();
                forced.unsafe_keys = keys.checked_keys().unwrap().unsafe_keys.clone();
                let warning = forced.unsafe_keys[0].warning();
                let forced =
                    profile_record(env, job, toolchains, output.clone(), None, options, forced);
                assert!(forced.warnings.contains(&warning), "{:?}", forced.warnings);
                assert_eq!(forced.unsafe_effects.len(), 2);
                let locked = profile_record(
                    env,
                    job,
                    toolchains,
                    output.clone(),
                    None,
                    options,
                    fields(None, from_lock, Vec::new()),
                );
                let tree_record = profile_record(
                    env,
                    job,
                    toolchains,
                    output,
                    None,
                    options,
                    fields(
                        Some(VendorRecord {
                            repo: "r".to_string(),
                            commit: None,
                            dirty: true,
                            path: Some(tree.display().to_string()),
                            head: None,
                            tag: None,
                        }),
                        from_tree,
                        warnings,
                    ),
                );
                (locked, tree_record)
            },
        );
        assert_eq!(
            plugins_of(&locked),
            [(
                "vendor:lunar".to_string(),
                Some("locked".to_string()),
                Some(Permission::Network)
            )]
        );
        assert_eq!(
            plugins_of(&tree_record),
            [(
                "vendor:lunar".to_string(),
                Some("probe".to_string()),
                Some(Permission::Network)
            )]
        );
        let warned = |what: &str| tree_record.warnings.iter().any(|w| w.contains(what));
        assert!(
            warned("plugin tools/broken of the vendor working tree is not recorded")
                && warned(
                    "plugin tools/linked of the vendor working tree is not recorded: tools/linked/plugin.toml: not a regular file"
                ),
            "{:?}",
            tree_record.warnings
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_records_the_plugins_of_vendors_without_features_that_acted_on_it() {
        use crate::config::lock::{Lock, LockedPlugin, LockedVendor};
        use crate::plugin::Permission;
        use crate::plugin::keys::{CheckedKeys, CheckedValue, KeyLayer, KeyValue};
        let root = vendor_dir("featureless-inputs")
            .parent()
            .unwrap()
            .join("featureless-inputs-chain");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        write_v2_feature(&vendor, "x/swap", "");
        let project = root.join("project");
        let copied = std::process::Command::new("cp")
            .arg("-r")
            .arg(fixture_project())
            .arg(&project)
            .status()
            .unwrap();
        assert!(copied.success());
        // lunar.toml lists the vendor without features extras, and the
        // repository with features acme.
        let url = "https://git.example.com/extras";
        let acme_url = "https://git.example.com/acme";
        let lunar_toml = fs::read_to_string(project.join("lunar.toml")).unwrap();
        assert_eq!(lunar_toml.matches("\nvendor = [\n").count(), 1);
        fs::write(
            project.join("lunar.toml"),
            lunar_toml.replacen(
                "\nvendor = [\n",
                &format!(
                    "\nvendor = [\n  {{\n    id = \"extras\",\n    local = \"../extras\",\n    url = \"{url}\",\n  }},\n\n  {{\n    id = \"acme\",\n    local = \"../acme\",\n    url = \"{acme_url}\",\n  }},\n\n"
                ),
                1,
            ),
        )
        .unwrap();
        // The lock: an embed plugin of lunar; a hook plugin, a key plugin
        // and an idle plugin of extras.
        let mut lock = Lock::load(&project).unwrap();
        let commit = lock.vendor("lunar").unwrap().commit.clone();
        let extras_commit = "e".repeat(40);
        let row = |name: &str, from: &str, commit: &str, permission, scope: &[&str]| LockedPlugin {
            name: name.to_string(),
            from: format!("vendor:{from}"),
            path: format!("tools/{name}"),
            commit: commit.to_string(),
            permission,
            scope: scope.iter().map(|s| s.to_string()).collect(),
            hooks: Vec::new(),
            gates: None,
            inspect: None,
        };
        lock.set_plugins(
            "vendor:lunar",
            vec![row("embedder", "lunar", &commit, Permission::Sandbox, &[])],
        );
        lock.set_vendor(LockedVendor {
            id: "extras".to_string(),
            url: url.to_string(),
            commit: extras_commit.clone(),
            from: "project".to_string(),
            branch: None,
            reference: None,
            tag: None,
        });
        lock.set_plugins(
            "vendor:extras",
            vec![
                row(
                    "hooked",
                    "extras",
                    &extras_commit,
                    Permission::Sandbox,
                    &["lunar"],
                ),
                row("idle", "extras", &extras_commit, Permission::Sandbox, &[]),
                row(
                    "keyed",
                    "extras",
                    &extras_commit,
                    Permission::None,
                    &["lunar"],
                ),
            ],
        );
        // acme, staged at its locked commit, has a plugin of its own.
        let acme_commit = "a".repeat(40);
        lock.set_vendor(LockedVendor {
            id: "acme".to_string(),
            url: acme_url.to_string(),
            commit: acme_commit.clone(),
            from: "project".to_string(),
            branch: None,
            reference: None,
            tag: None,
        });
        lock.set_plugins(
            "vendor:acme",
            vec![row("acmed", "acme", &acme_commit, Permission::Sandbox, &[])],
        );
        fs::write(Lock::path(&project), lock.to_toml().unwrap()).unwrap();
        // A working tree with the content of the locked commit: it
        // declares the embed plugin as locked.
        let tree = root.join("tree");
        fs::create_dir_all(tree.join("tools/embedder")).unwrap();
        fs::write(
            tree.join("vendor.toml"),
            "schema = 1\nid = \"lunar\"\nname = \"Test\"\nnamespace = \"\"\nvisibility = \"public\"\nbranches = [\"*\"]\nplugins = [\"tools/embedder\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        )
        .unwrap();
        fs::write(
            tree.join("tools/embedder/plugin.toml"),
            "name = \"embedder\"\nhooks = [\"embed\"]\npermission = \"sandbox\"\nschema = 1\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n",
        )
        .unwrap();
        // The hook of hooked ran; only the OEM layer writes the key of
        // keyed; idle did nothing.
        let keys = CheckedKeys {
            values: vec![CheckedValue {
                key: "fx.on".to_string(),
                value: KeyValue::Bool(true),
                origins: vec!["boards/oem/x.toml:3".to_string()],
                layers: vec![KeyLayer::Oem],
                plugin: "keyed".to_string(),
                from: "vendor:extras".to_string(),
            }],
            ..CheckedKeys::default()
        };
        let ran = [
            ("embedder".to_string(), "vendor:lunar".to_string()),
            ("hooked".to_string(), "vendor:extras".to_string()),
        ];
        let acted = acted_plugins(&ran, &keys);
        let config = profile("features = [\"x/swap\"]");
        let resolved = resolve(&vendor, &config).0.unwrap().unwrap();
        let fields = |vendor: Option<VendorRecord>, plugins| ProfileFields {
            profile: "p".to_string(),
            version: "1".to_string(),
            package_version: "1".to_string(),
            uname_suffix: "-x".to_string(),
            channel: None,
            vendors: lunar_rows(vendor),
            features: Vec::new(),
            not_loaded: resolved.not_loaded.clone(),
            plugin_records: BTreeMap::new(),
            cmdline: None,
            unsafe_keys: Vec::new(),
            warnings: Vec::new(),
            suppressed: BTreeMap::new(),
            stock: crate::device::data::StockStatus::unchecked(None, "why"),
            plugins,
        };
        let locked_record = VendorRecord {
            repo: "r".to_string(),
            commit: Some(commit.clone()),
            dirty: false,
            path: None,
            head: None,
            tag: None,
        };
        let tree_record = VendorRecord {
            repo: "r".to_string(),
            commit: None,
            dirty: true,
            path: Some(tree.display().to_string()),
            head: None,
            tag: None,
        };
        let acme_row = vendor::RepoRecord {
            id: "acme".to_string(),
            record: VendorRecord {
                repo: acme_url.to_string(),
                commit: Some(acme_commit.clone()),
                dirty: false,
                path: None,
                head: None,
                tag: None,
            },
        };
        let (locked, from_tree, empty, idle, both) = with_build_parts_in(
            &project,
            &resolved,
            &root,
            |env, job, toolchains, output, options| {
                let lock = Lock::load(&env.project.root).unwrap();
                let record = |rows: Vec<vendor::RepoRecord>, acted: &[(String, String)]| {
                    let (plugins, warnings) = plugin_inputs(
                        env.project,
                        &env.home.tmp_dir().unwrap(),
                        &lock,
                        &rows,
                        acted,
                    );
                    assert!(warnings.is_empty(), "{warnings:?}");
                    let lunar = rows.iter().find(|r| r.id == "lunar");
                    profile_record(
                        env,
                        job,
                        toolchains,
                        output.clone(),
                        None,
                        options,
                        fields(lunar.map(|r| r.record.clone()), plugins),
                    )
                };
                (
                    record(lunar_rows(Some(locked_record.clone())), &acted),
                    record(lunar_rows(Some(tree_record.clone())), &acted),
                    // A build that selects nothing and stages no vendor,
                    // whose plan hook ran (without a record).
                    record(Vec::new(), &acted[1..2]),
                    // One where no plugin of extras acted.
                    record(Vec::new(), &[]),
                    // One that staged lunar's repository and acme's.
                    record(
                        [
                            lunar_rows(Some(locked_record.clone())),
                            vec![acme_row.clone()],
                        ]
                        .concat(),
                        &acted,
                    ),
                )
            },
        );
        // The same inputs from the lock and from a working tree that holds
        // the locked commit.
        assert_eq!(locked.trust, from_tree.trust);
        let plugins = |record: &BuildRecord| -> Vec<(String, Option<String>, Option<Permission>)> {
            record
                .trust
                .iter()
                .filter(|u| u.kind == "plugin")
                .map(|u| (u.from.clone(), u.name.clone(), u.permission))
                .collect()
        };
        let extras_rows = |record: &BuildRecord| {
            record
                .trust
                .iter()
                .filter(|u| u.kind == "vendor" && u.url == url)
                .count()
        };
        let named = |from: &str, name: &str, permission| {
            (from.to_string(), Some(name.to_string()), Some(permission))
        };
        assert_eq!(
            plugins(&locked),
            [
                named("vendor:lunar", "embedder", Permission::Sandbox),
                named("vendor:extras", "hooked", Permission::Sandbox),
                named("vendor:extras", "keyed", Permission::None),
            ],
            "{:?}",
            locked.trust
        );
        assert_eq!(extras_rows(&locked), 1, "{:?}", locked.trust);
        // The plugins of every staged repository with features.
        assert_eq!(
            plugins(&both),
            [
                named("vendor:lunar", "embedder", Permission::Sandbox),
                named("vendor:acme", "acmed", Permission::Sandbox),
                named("vendor:extras", "hooked", Permission::Sandbox),
                named("vendor:extras", "keyed", Permission::None),
            ],
            "{:?}",
            both.trust
        );
        assert_eq!(
            plugins(&empty),
            [named("vendor:extras", "hooked", Permission::Sandbox)]
        );
        assert_eq!(extras_rows(&empty), 1, "{:?}", empty.trust);
        assert_eq!(plugins(&idle), []);
        assert_eq!(extras_rows(&idle), 0, "{:?}", idle.trust);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_that_stages_no_vendor_writes_a_build_json_that_verify_accepts() {
        use crate::kmi::scan::tests::{FEATURE, feature, runtime_vendor};
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/resolve-features-tests/no-vendor-scan");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        runtime_vendor(&vendor);
        feature(&vendor, "core/a", FEATURE);
        let project = Project::load(&fixture_project()).unwrap();
        // The empty profile stages no vendor.
        assert!(resolve(&vendor, &profile("")).0.unwrap().is_none());
        // What stage_features hands the build then: no vendor record and
        // nothing planned.
        let unstaged = ResolvedFeatures {
            view: staged::StagedView::single(&vendor, Vec::new()),
            records: vec![vendor::RepoRecord {
                id: "lunar".to_string(),
                record: VendorRecord {
                    repo: "r".to_string(),
                    commit: None,
                    dirty: true,
                    path: None,
                    head: None,
                    tag: None,
                },
            }],
            menu: feature::Menu::default(),
            planned: Vec::new(),
            private: Vec::new(),
            not_loaded: ModulesNotLoaded::default(),
            plugin_records: BTreeMap::new(),
            hook_selects: HookSelects::new(),
            option_sources: OptionSources::new(),
            providers: Providers::new(),
            module_groups: Vec::new(),
            embed_hooks: Vec::new(),
            warnings: Vec::new(),
            inactive: BTreeSet::new(),
        };
        let tree = VendorRecord {
            repo: "r".to_string(),
            commit: None,
            dirty: true,
            path: Some(vendor.display().to_string()),
            head: None,
            tag: None,
        };
        let verify_home = Home::new(root.join("verify-home"));
        verify_home.ensure().unwrap();
        // A vendor with a runtime provider (plan hooks that select
        // nothing) and one without (an empty profile).
        for (id, runtime) in [("with-runtime", true), ("without-runtime", false)] {
            if !runtime {
                fs::write(vendor.join("rust/lunar/manifest.toml"), FEATURE).unwrap();
            }
            let index = VendorIndex::from_dir(&vendor).unwrap();
            // The index was loaded for the plugins' requirements: the
            // build sets up a scan of no feature, and the pipeline runs it.
            let home = Home::new(root.join("home"));
            home.ensure().unwrap();
            let scan = crate::kmi::scan::ScanJob::new(&project, &home, &index, []).unwrap();
            // The plugin does not run; with a runtime the build scans for
            // the markers of its working tree's plugin.toml.
            assert_eq!(
                scan.markers
                    .as_ref()
                    .map(|t| t.markers.image.symbols.is_empty()),
                runtime.then_some(false),
                "{id}"
            );
            scan.scan(&staged::StagedView::single(&vendor, Vec::new()))
                .unwrap();
            let mut with_vendor = PluginRecords::new();
            add_scan_record(
                Some(&scan),
                &lunar_rows(Some(tree.clone())),
                &mut with_vendor,
            )
            .unwrap();
            assert_eq!(with_vendor.len(), 1, "{with_vendor:?}");
            let mut plugin_records = PluginRecords::new();
            add_scan_record(Some(&scan), &[], &mut plugin_records).unwrap();
            let record =
                with_build_parts(&unstaged, &root, |env, job, toolchains, output, options| {
                    profile_record(
                        env,
                        job,
                        toolchains,
                        output,
                        None,
                        options,
                        ProfileFields {
                            profile: "p".to_string(),
                            version: "1".to_string(),
                            package_version: "1".to_string(),
                            uname_suffix: "-x".to_string(),
                            channel: None,
                            vendors: Vec::new(),
                            features: Vec::new(),
                            not_loaded: ModulesNotLoaded::default(),
                            plugin_records,
                            cmdline: None,
                            unsafe_keys: Vec::new(),
                            warnings: Vec::new(),
                            suppressed: BTreeMap::new(),
                            stock: crate::device::data::StockStatus::unchecked(None, "why"),
                            plugins: Vec::new(),
                        },
                    )
                });
            // As build() writes it, and as lunar verify reads it.
            let dist = verify_home.root().join("dist").join(id);
            fs::create_dir_all(&dist).unwrap();
            fs::write(
                dist.join(BUILD_FILE),
                serde_json::to_string_pretty(&record).unwrap(),
            )
            .unwrap();
            fs::write(
                dist.join("vmlinux.symvers"),
                "0x00000001\tprintk\tvmlinux\tEXPORT_SYMBOL\t\n",
            )
            .unwrap();
            if let Err(err) = crate::device::verify::load_build(&project, &verify_home, id) {
                panic!("{id}: {err:#}");
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_plan_hook_that_ran_counts_though_the_build_selects_nothing() {
        if sandbox_skipped("a_plan_hook_that_ran_counts_though_the_build_selects_nothing") {
            return;
        }
        let dir = vendor_dir("ran-selects-nothing");
        let home = Home::new(dir.with_extension("home"));
        home.ensure().unwrap();
        let mut hooks = resolution_hooks(&home, &dir, false);
        // A key written empty: the plan hook runs and selects nothing.
        let config = profile("[modules]\nblock = []");
        let result = resolve_features_with(
            &config,
            &source(),
            &[],
            false,
            &embed::ModuleGroups::default(),
            &mut hooks,
            &mut || VendorIndex::from_dir(&dir),
            &mut |_, _| anyhow::bail!("nothing is staged"),
        )
        .unwrap();
        assert!(result.is_none());
        let ran = [("module-blocklist".to_string(), "project".to_string())];
        assert_eq!(hooks.ran(), ran);
        let acted = acted_plugins(hooks.ran(), config.checked_keys().unwrap());
        assert_eq!(acted, ran);
    }

    #[test]
    fn renamed_providers_survive_a_deleted_vendor_tree() {
        use crate::qemu::{self, CheckStatus, Expect};
        if sandbox_skipped("renamed_providers") {
            return;
        }
        let root = vendor_dir("renamed-providers")
            .parent()
            .unwrap()
            .join("renamed-chain");
        let _ = fs::remove_dir_all(&root);
        let vendor = root.join("vendor");
        write_blocklist_feature(&vendor);
        write_v2_feature(
            &vendor,
            "x/info",
            "[provides]\nbuild_info = {}\n[test]\nexists = [\"/identity/version\"]\nexpect = { \"/identity/version\" = \"version\", \"/identity/blocked\" = \"modules_not_loaded\" }\n",
        );
        write_v2_feature(&vendor, "x/rl", RUST_RUNTIME);
        write_v2_feature(&vendor, "rust/lunar", "");
        let rust_build = vendor.join("x/rl/build.toml");
        fs::write(
            &rust_build,
            fs::read_to_string(&rust_build)
                .unwrap()
                .replace("rl.c", "main.rs"),
        )
        .unwrap();
        fs::rename(vendor.join("x/rl/rl.c"), vendor.join("x/rl/main.rs")).unwrap();
        let config = profile(
            "features = [\"x/info\", \"x/rl\", \"rust/lunar\"]\n[modules]\nblock = [\"test-module\"]",
        );
        let resolved = resolve(&vendor, &config).0.unwrap().unwrap();
        // x/rl provides the Rust runtime itself, so its Rust sources
        // require no rust/lunar: the profile's order stands.
        assert_eq!(
            feature_names(&resolved),
            [
                (BLOCKLIST.to_string(), FeatureMode::Builtin),
                ("x/info".to_string(), FeatureMode::Builtin),
                ("x/rl".to_string(), FeatureMode::Builtin),
                ("rust/lunar".to_string(), FeatureMode::Builtin),
            ]
        );
        assert!(
            blocklist_lines(&resolved)
                .contains(&"CONFIG_LUNAR_CORE_BLOCKLIST_NAMES=\"test_module\"".to_string()),
            "{:?}",
            blocklist_lines(&resolved)
        );
        let record = provider_record(&resolved, &root);
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(
            value["runtime_checks"].as_array().unwrap().len(),
            3,
            "runtime checks must be written to build.json"
        );
        assert_eq!(
            value["expect"]["modules_not_loaded"]["logs"],
            serde_json::json!({"test_module": [BLOCKED_LOG]})
        );
        assert!(value["capabilities"].get("module_blocklist").is_none());
        let home = Home::new(root.join("home"));
        home.write(
            "dist/renamed/build.json",
            serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
        fs::remove_dir_all(&vendor).unwrap();
        let project = Project::load(&fixture_project()).unwrap();
        let target = qemu::load_target(&project, &home, "renamed").unwrap();
        let log = "Booting Linux\nRun /init as init process\nLUNAR-BOOT uname=6.1.138-android14-11-lunar-1\nLUNAR-EXISTS /identity/version=1\nLUNAR-SYSFS /identity/version=1\nLUNAR-SYSFS /identity/blocked=test_module,\nlunar: module test-module is blocked by the kernel blocklist\nLUNAR-DONE\n";
        let observed = qemu::parse_log_with(log, &target.not_loaded_logs);
        let checks = qemu::judge(&observed, &Expect::of(&target, &[]), false, 120);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
        assert_eq!(
            observed.module_messages,
            ["lunar: module test-module is blocked by the kernel blocklist"]
        );
        let events = qemu::modules::parse_set_boot(
            "LUNAR-BEGIN seq=1 part=vendor_dlkm file=test_module.ko\nlunar: module test-module is blocked by the kernel blocklist\nLUNAR-RESULT seq=1 part=vendor_dlkm file=test_module.ko rc=0\n",
        );
        let result = qemu::modules::classify(
            "test_module",
            &events.results[&1],
            crate::build::not_loaded::logs_of(&target.not_loaded_logs, "test_module"),
        );
        assert_eq!(result.conclusion, qemu::modules::Conclusion::Blocked);
        assert_eq!(target.kmi.as_deref(), Some("android14-6.1:11"));
        let mut legacy = value;
        legacy.as_object_mut().unwrap().remove("capabilities");
        legacy.as_object_mut().unwrap().remove("runtime_checks");
        legacy["kmi"] = serde_json::json!({"label": "not-the-kernel-release"});
        home.write(
            "dist/renamed/build.json",
            serde_json::to_string(&legacy).unwrap(),
        )
        .unwrap();
        let target = qemu::load_target(&project, &home, "renamed").unwrap();
        assert_eq!(target.kmi.as_deref(), Some("android14-6.1:11"));
        let checks = qemu::judge(&observed, &Expect::of(&target, &[]), false, 120);
        assert!(checks.iter().all(|check| check.status != CheckStatus::Fail));
        assert_eq!(
            checks
                .iter()
                .filter(|check| check.status == CheckStatus::Skip)
                .count(),
            2
        );
        legacy["capabilities"] = serde_json::json!({});
        legacy["runtime_checks"] = serde_json::json!([]);
        home.write(
            "dist/renamed/build.json",
            serde_json::to_string(&legacy).unwrap(),
        )
        .unwrap();
        let target = qemu::load_target(&project, &home, "renamed").unwrap();
        let checks = qemu::judge(&observed, &Expect::of(&target, &[]), false, 120);
        assert!(
            !checks
                .iter()
                .any(|check| check.name.ends_with("legacy_record"))
        );
        let notes = qemu::boot_notes(&target, &observed);
        assert!(
            notes
                .iter()
                .any(|note| note == "the build selected no feature with runtime checks")
        );
        assert!(
            notes.iter().any(|note| note
                == "the build has no build_info provider: build identity was not checked")
        );
    }

    #[test]
    fn a_module_feature_with_generated_files_is_an_error() {
        let dir = vendor_dir("generated-module-mode");
        let manifest = dir.join(SWAP).join("manifest.toml");
        let text = fs::read_to_string(&manifest)
            .unwrap()
            .replace("modes = [\"builtin\"]", "modes = [\"builtin\", \"module\"]");
        fs::write(&manifest, text).unwrap();
        let config = profile(&format!(
            "features = [{{ name = \"{SWAP}\", mode = \"module\" }}]"
        ));
        // core/module_swap names its plugin, which selects it builtin: a
        // profile that names it, in any mode, is refused first.
        let err = resolve(&dir, &config).0.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("config.invalid"),
            "{err:#}"
        );
        let err = err.to_string();
        assert!(err.contains("E-PLUGIN-DIRECT"), "{err}");
    }

    /// `[provides] rust_runtime` with the values of the lunar vendor.
    const RUST_RUNTIME: &str = "[provides]\nrust_runtime = { plugin = \"lunar-rust\", crates = [\"lunar\", \"lunar_core\"], ctypes_prefix = \"::lunar::ffi\", legacy_lookup = \"lunar_symbol_get_legacy\", ext_feature = \"core/ext\", ext_layout = \"core/ext_layout.rs\" }\n";

    #[test]
    fn rust_objects_require_a_selected_valid_runtime_provider() {
        let dir = vendor_dir("rust-handshake");
        write_v2_feature(&dir, "rust/lunar", "");
        write_v2_feature(&dir, "x/rust", "");
        let build = dir.join("x/rust/build.toml");
        fs::write(
            &build,
            fs::read_to_string(&build)
                .unwrap()
                .replace("rust.c", "main.rs"),
        )
        .unwrap();
        fs::rename(dir.join("x/rust/rust.c"), dir.join("x/rust/main.rs")).unwrap();
        let config = profile("features = [\"x/rust\", \"rust/lunar\"]");
        let err = resolve(&dir, &config).0.unwrap_err().to_string();
        assert!(
            err.contains("E-PROV") && err.contains("provides rust_runtime"),
            "{err}"
        );
        write_v2_feature(&dir, "x/rl", RUST_RUNTIME);
        let err = resolve(&dir, &config).0.unwrap_err().to_string();
        assert!(err.contains("E-PROV") && err.contains("selected"), "{err}");
        let config = profile("features = [\"x/rust\", \"x/rl\", \"rust/lunar\"]");
        let resolved = resolve(&dir, &config).0.unwrap().unwrap();
        capability::check_rust_runtime(&resolved.planned, &resolved.providers).unwrap();
        let index = VendorIndex::from_dir(&dir).unwrap();
        let runtime = rust_runtime::of(&index).unwrap().unwrap();
        assert_eq!(runtime.feature, "x/rl");
        assert_eq!(runtime.plugin(), "lunar-rust");
        assert_eq!(runtime.crates(), ["lunar", "lunar_core"]);
        // A value that reaches bindgen and breaks the rules stops every
        // plan, with or without Rust objects.
        let manifest = dir.join("x/rl/manifest.toml");
        let good = fs::read_to_string(&manifest).unwrap();
        fs::write(
            &manifest,
            good.replace("::lunar::ffi", "::lunar::ffi $(id)"),
        )
        .unwrap();
        for config in [&config, &profile("features = [\"rust/lunar\"]")] {
            let err = resolve(&dir, config).0.unwrap_err();
            assert!(
                format!("{err:#}").contains("[provides] rust_runtime of x/rl: ctypes_prefix"),
                "{err:#}"
            );
            assert_eq!(
                crate::infra::error::error_report(&err).code,
                "config.invalid",
                "{err:#}"
            );
        }
        // An older vendor that still declares rust_markers.
        fs::write(
            &manifest,
            good.replace(
                RUST_RUNTIME,
                "[provides]\nrust_markers = { protocol = 1 }\n",
            ),
        )
        .unwrap();
        let index = VendorIndex::from_dir(&dir).unwrap();
        assert!(
            index.problems.iter().any(|p| p.code == codes::E_PROV
                && p.feature.as_deref() == Some("x/rl")
                && p.message == rust_runtime::RUST_MARKERS_GONE),
            "{:?}",
            index.problems
        );
        let err = resolve(&dir, &config).0.unwrap_err().to_string();
        assert!(
            err.contains("E-PROV")
                && err.contains("rust_markers is no longer read: declare rust_runtime"),
            "{err}"
        );
    }

    #[test]
    fn runtime_checks_preserve_feature_skip_reasons() {
        let dir = vendor_dir("runtime-skip");
        write_v2_feature(
            &dir,
            "x/skipped",
            "[test]\nexists = [\"/unavailable\"]\nskip_reason = \"requires a device\"\n",
        );
        let config = profile("features = [\"x/skipped\"]");
        let checks = runtime::resolve(&resolve(&dir, &config).0.unwrap().unwrap().planned);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].skip_reason.as_deref(), Some("requires a device"));
        let manifest = dir.join("x/skipped/manifest.toml");
        fs::write(
            &manifest,
            fs::read_to_string(&manifest)
                .unwrap()
                .replace("requires a device", "  "),
        )
        .unwrap();
        let checks = runtime::resolve(&resolve(&dir, &config).0.unwrap().unwrap().planned);
        assert_eq!(checks[0].skip_reason, None);
    }

    #[test]
    fn until_serializes_as_the_stage_name() {
        assert_eq!(
            serde_json::to_value(Until::Configure).unwrap(),
            serde_json::json!("configure")
        );
    }

    fn locked(component: &str, commit: &str) -> LockedToolchain {
        LockedToolchain {
            component: component.to_string(),
            version: String::new(),
            repo: "https://example.com/r".to_string(),
            reference: "main".to_string(),
            commit: commit.to_string(),
            subdir: "linux-x86".to_string(),
            content_sha256: "0".repeat(64),
        }
    }

    #[test]
    fn toolchain_hash_depends_on_content_not_order() {
        let a = locked("clang", &"a".repeat(40));
        let b = locked("build-tools", &"b".repeat(40));
        let one = toolchain_hash(&[a.clone(), b.clone()]);
        assert_eq!(one.len(), 12);
        assert_eq!(one, toolchain_hash(&[b.clone(), a.clone()]));
        let changed = LockedToolchain {
            commit: "c".repeat(40),
            ..a
        };
        assert_ne!(one, toolchain_hash(&[changed, b]));
    }

    #[test]
    fn kernel_version_is_read_from_the_makefile() {
        let text = "# SPDX\nVERSION = 6\nPATCHLEVEL = 1\nSUBLEVEL = 138\nEXTRAVERSION =\n";
        assert_eq!(
            kernel_version_from_makefile(text).as_deref(),
            Some("6.1.138")
        );
        assert_eq!(kernel_version_from_makefile("VERSION = 6\n"), None);
        assert_eq!(
            kernel_version_from_makefile("VERSION = x\nPATCHLEVEL = 1\nSUBLEVEL = 2\n"),
            None
        );
    }

    #[test]
    fn baseline_paths_use_tag_and_hash() {
        assert_eq!(
            baseline_relative("android14-6.1-2025-06_r17", "abc"),
            Path::new("cache/baselines/android14-6.1-2025-06_r17/abc")
        );
        assert_eq!(dist_relative("x"), Path::new("dist/x"));
    }

    #[test]
    fn baseline_state_compares_recorded_make_vars() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/build/baseline");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let vars = BTreeMap::from([("LLVM".to_string(), "1".to_string())]);
        assert_eq!(baseline_state(&dir, &vars).unwrap(), BaselineState::Missing);
        fs::write(dir.join(BUILD_FILE), r#"{"tag": "t"}"#).unwrap();
        assert_eq!(baseline_state(&dir, &vars).unwrap(), BaselineState::Current);
        fs::write(dir.join(BUILD_FILE), r#"{"make_vars": {"LLVM": "1"}}"#).unwrap();
        assert_eq!(baseline_state(&dir, &vars).unwrap(), BaselineState::Current);
        fs::write(
            dir.join(BUILD_FILE),
            r#"{"make_vars": {"LLVM": "1", "RUSTC_FORCE_RUSTC_VERSION": "rustc-android"}}"#,
        )
        .unwrap();
        assert_eq!(baseline_state(&dir, &vars).unwrap(), BaselineState::Stale);
    }

    #[test]
    fn baseline_commands_keep_force_and_quote_the_tag() {
        assert_eq!(
            baseline_command("android14-6.1", "android14-6.1-2025-06_r17", false),
            "lunar baseline android14-6.1 --tag android14-6.1-2025-06_r17"
        );
        assert_eq!(
            baseline_command("s", "t", true),
            "lunar baseline s --tag t --force"
        );
        assert_eq!(
            baseline_command("s", "t; touch x", false),
            "lunar baseline s --tag 't; touch x'"
        );
        assert_eq!(
            baseline_command("s", "-t", false),
            "lunar baseline s --tag=-t"
        );
    }

    fn source() -> Source {
        let text = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../templates/project/sources/android14-6.1.toml"),
        )
        .unwrap();
        toml::from_str(&text).unwrap()
    }

    /// The kernel log line of the fixture of the module blocklist plugin.
    const BLOCKED_LOG: &str = "lunar: module {name} is blocked by the kernel blocklist";

    /// Whether the sandbox tests are skipped (no bubblewrap and
    /// `LUNAR_TEST_SKIP_SANDBOX=1`): the build hooks cannot run.
    fn sandbox_skipped(test: &str) -> bool {
        crate::plugin::hook::testing::bwrap(test).is_none()
    }

    /// A profile, its keys checked against the fixture of the module
    /// blocklist plugin.
    fn profile(extra: &str) -> Profile {
        let mut profile = crate::config::extends::parse(&format!(
            "name = \"p\"\nsource = \"android14-6.1\"\n{extra}"
        ))
        .unwrap();
        crate::plugin::keys::check_profile_with(
            &mut profile,
            &crate::plugin::hook::testing::registry(&[
                crate::plugin::hook::testing::blocklist_plugin_dir(),
            ]),
        )
        .unwrap();
        profile
    }

    fn write_feature(dir: &Path, name: &str, spec_extra: &str, modes: &str) {
        let feature = dir.join(name);
        fs::create_dir_all(feature.join("patches")).unwrap();
        fs::write(
            feature.join("manifest.toml"),
            format!(
                "name = \"{name}\"\n[origin]\nkind = \"original\"\n[support]\nmodes = {modes}\nbranches = [\"*\"]\n{spec_extra}\n[preset]\nenable = true\n"
            ),
        )
        .unwrap();
        fs::write(feature.join("README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(feature.join("config.toml"), "[enable]\n").unwrap();
        fs::write(
            feature.join(format!("{name}.c")),
            "// SPDX-License-Identifier: GPL-2.0\n",
        )
        .unwrap();
    }

    /// The feature that the fixture of the module blocklist plugin selects,
    /// with the `names` option it sets.
    fn write_blocklist_feature(dir: &Path) {
        write_v2_feature(dir, BLOCKLIST, "");
        let config = dir.join(BLOCKLIST).join("config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{text}\n[names]\ntype = \"string\"\n")).unwrap();
    }

    /// The fragment lines of the blocklist feature of `resolved`.
    fn blocklist_lines(resolved: &ResolvedFeatures) -> Vec<String> {
        resolved
            .planned
            .iter()
            .filter(|f| f.spec.name == BLOCKLIST)
            .flat_map(feature::fragment_lines)
            .collect()
    }

    fn vendor_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/resolve-features-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        write_blocklist_feature(&dir);
        write_feature(
            &dir,
            "cpufreq",
            "[stock]\nreplaces = [\"qcom-cpufreq-hw\"]\n",
            "[\"builtin\", \"module\"]",
        );
        write_feature(&dir, "plain", "", "[\"builtin\", \"module\"]");
        write_swap_feature(&dir);
        fs::create_dir_all(dir.join("blocklists")).unwrap();
        fs::write(
            dir.join("blocklists/debug.toml"),
            "description = \"d\"\nmodules = [\"rdbg\", \"qcom_cpufreq_hw\"]\n",
        )
        .unwrap();
        dir
    }

    fn resolve(
        dir: &Path,
        profile: &Profile,
    ) -> (Result<Option<ResolvedFeatures>>, Vec<Vec<String>>) {
        resolve_swap(dir, profile, &embed::ModuleGroups::default())
    }

    /// The fixture of the vendor's module-swap plugin (plan and embed).
    fn swap_plugin_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/embed/module-swap")
    }

    /// `core/module_swap` as the vendor declares it for the embed stage: a
    /// blob directory bound to `LUNAR_SWAP_BLOBS` for `generated_blobs.S`
    /// and the table header.
    fn write_swap_feature(dir: &Path) {
        write_v2_feature(dir, SWAP, "plugin = \"module-swap\"\n");
        fs::write(
            dir.join(SWAP).join("build.toml"),
            concat!(
                "object = [\n",
                "  { name = \"module_swap\", sources = [\"module_swap.c\"], when = \"enable\" },\n",
                "  { name = \"generated_blobs\", modinfo = \"none\", sources = [\"generated_blobs.S\"], when = \"enable\" },\n",
                "]\n\n[flags]\n",
                "generated = [\"blobs/\", \"generated_blobs.S\", \"generated_table.h\"]\n",
                "kbuild_extra = \"\"\"\n",
                "AFLAGS_generated_blobs.o := -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs\n",
                "\"\"\"\n",
            ),
        )
        .unwrap();
    }

    /// `dir` as a vendor that declares the module-swap fixture plugin, with
    /// the embed hook, in its vendor.toml.
    fn declare_swap_plugin(dir: &Path) {
        fs::write(
            dir.join("vendor.toml"),
            "name = \"Test\"\nbranches = [\"*\"]\nid = \"lunar\"\nnamespace = \"\"\nplugins = [\"plugins/module-swap\"]\nschema = 1\nvisibility = \"private\"\n\n[license]\nspdx = \"GPL-2.0-only\"\n",
        )
        .unwrap();
        let plugin = dir.join("plugins/module-swap");
        fs::create_dir_all(&plugin).unwrap();
        for file in ["plugin.toml", "swap.py"] {
            fs::copy(swap_plugin_fixture().join(file), plugin.join(file)).unwrap();
        }
    }

    /// The module-swap plugin of `dir` as the vendor's.
    fn vendor_swap_plugin(dir: &Path) -> crate::plugin::hook::HookPlugin {
        let path = dir.join("plugins/module-swap");
        crate::plugin::hook::HookPlugin {
            plugin: crate::plugin::discover::parse(
                &path,
                fs::read_to_string(path.join("plugin.toml")).unwrap(),
                crate::plugin::Origin::Vendor {
                    id: "lunar".to_string(),
                    owner: "lunar".to_string(),
                    url: "https://example.com/v.git".to_string(),
                    path: "plugins/module-swap".to_string(),
                    commit: "0".repeat(40),
                },
            )
            .unwrap(),
            problem: None,
        }
    }

    /// The lunar-built group `groups/demo/wifi` and the module sets `sets`.
    fn lunar_groups(sets: &[&str]) -> embed::ModuleGroups {
        embed::ModuleGroups {
            sets: sets.iter().map(|s| s.to_string()).collect(),
            groups: vec![ResolvedGroup {
                id: "groups/demo/wifi".to_string(),
                location: module_groups::GroupLocation {
                    vendor: Some("qcom".to_string()),
                    branch: Some("android14-6.1".to_string()),
                    path: Some("wifi".to_string()),
                    commit: Some("1".repeat(40)),
                    ..module_groups::GroupLocation::default()
                },
                built_by: BuiltBy::Lunar,
                config: Vec::new(),
                exclude_modules: Vec::new(),
            }],
        }
    }

    /// The build hooks of the resolution tests: the blocklist plugin as the
    /// project's, and the module-swap plugin as the vendor's when `dir`
    /// declares it (`shadow`: a project plugin of its name shadows it).
    fn resolution_hooks<'a>(home: &'a Home, dir: &Path, shadow: bool) -> BuildHooks<'a> {
        let mut hooks = crate::plugin::hook::testing::hooks(
            home,
            &[crate::plugin::hook::testing::blocklist_plugin_dir()],
            crate::plugin::hook::testing::bwrap("resolve"),
        );
        if let BuildHooks::Given { plugins, .. } = &mut hooks {
            let declared = dir.join("plugins/module-swap").is_dir();
            if shadow {
                // The project's plugin of the same name runs instead: its
                // plan hook selects core/module_swap.
                plugins.plugins.push(crate::plugin::hook::HookPlugin {
                    plugin: crate::plugin::hook::testing::project_plugin(&project_swap_plugin(dir)),
                    problem: None,
                });
                if declared {
                    plugins.shadowed.push(crate::plugin::vendor::Shadowed {
                        name: "module-swap".to_string(),
                        from: "vendor:lunar".to_string(),
                        path: "plugins/module-swap".to_string(),
                        by: PathBuf::from("/project/plugins/module-swap"),
                    });
                }
            } else if declared {
                plugins.plugins.push(vendor_swap_plugin(dir));
            }
        }
        hooks
    }

    /// A project plugin `module-swap` next to the vendor `dir`: the
    /// module-swap fixture with its plan hook only (a project plugin has no
    /// embed hook).
    fn project_swap_plugin(dir: &Path) -> PathBuf {
        let plugin = dir.with_extension("project").join("module-swap");
        let _ = fs::remove_dir_all(&plugin);
        fs::create_dir_all(&plugin).unwrap();
        let manifest = fs::read_to_string(swap_plugin_fixture().join("plugin.toml"))
            .unwrap()
            .replace("  \"embed\",\n", "");
        fs::write(plugin.join("plugin.toml"), manifest).unwrap();
        fs::copy(
            swap_plugin_fixture().join("swap.py"),
            plugin.join("swap.py"),
        )
        .unwrap();
        plugin
    }

    /// Makes the plan hook of the module-swap plugin of `dir` select
    /// `selects` whether or not the build has lunar-built module groups.
    fn swap_plugin_selects(dir: &Path, selects: &[&str]) {
        let script = dir.join("plugins/module-swap/swap.py");
        let text = fs::read_to_string(&script).unwrap();
        let old =
            "        if context.get(\"groups\"):\n            result[\"select\"] = [FEATURE]\n";
        assert!(text.contains(old), "{text}");
        let list = selects
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &script,
            text.replace(old, &format!("        result[\"select\"] = [{list}]\n")),
        )
        .unwrap();
    }

    fn resolve_swap(
        dir: &Path,
        profile: &Profile,
        groups: &embed::ModuleGroups,
    ) -> (Result<Option<ResolvedFeatures>>, Vec<Vec<String>>) {
        resolve_hooked(dir, profile, groups, false)
    }

    fn resolve_hooked(
        dir: &Path,
        profile: &Profile,
        groups: &embed::ModuleGroups,
        shadow: bool,
    ) -> (Result<Option<ResolvedFeatures>>, Vec<Vec<String>>) {
        let home = Home::new(dir.with_extension("home"));
        home.ensure().unwrap();
        let mut hooks = resolution_hooks(&home, dir, shadow);
        resolve_with(dir, profile, groups, &mut hooks, &mut |_| {})
    }

    /// [`resolve_hooked`] with the build hooks `hooks`; `on_stage` runs
    /// after each staging call, with the staged names (the staged tree is
    /// `dir` itself).
    fn resolve_with(
        dir: &Path,
        profile: &Profile,
        groups: &embed::ModuleGroups,
        hooks: &mut BuildHooks<'_>,
        on_stage: &mut dyn FnMut(&[String]),
    ) -> (Result<Option<ResolvedFeatures>>, Vec<Vec<String>>) {
        let mut calls = Vec::new();
        let result = resolve_features_with(
            profile,
            &source(),
            &[Fragment {
                name: "profile-inline".to_string(),
                text: profile.config.join("\n"),
                origins: BTreeMap::new(),
            }],
            false,
            groups,
            hooks,
            &mut || {
                let mut index = VendorIndex::from_dir(dir)?;
                crate::kmi::scan::tests::attach_toy(dir, &mut index);
                Ok(index)
            },
            &mut |index, names| {
                calls.push(names.to_vec());
                on_stage(names);
                Ok(staged_in(index, dir))
            },
        );
        (result, calls)
    }

    /// The build.json rows of a build that staged lunar's repository alone,
    /// as `vendor` (none without it).
    fn lunar_rows(vendor: Option<VendorRecord>) -> Vec<vendor::RepoRecord> {
        vendor
            .map(|record| vendor::RepoRecord {
                id: "lunar".to_string(),
                record,
            })
            .into_iter()
            .collect()
    }

    /// What staging of `index` hands back when every repository is staged
    /// in `dir`.
    fn staged_in(index: &VendorIndex, dir: &Path) -> vendor::Staged {
        vendor::Staged {
            view: staged::StagedView::of(index, |_| dir.to_path_buf()),
            records: vec![vendor::RepoRecord {
                id: "lunar".to_string(),
                record: VendorRecord {
                    repo: "r".to_string(),
                    commit: None,
                    dirty: true,
                    path: None,
                    head: None,
                    tag: None,
                },
            }],
        }
    }

    fn feature_names(resolved: &ResolvedFeatures) -> Vec<(String, FeatureMode)> {
        resolved
            .planned
            .iter()
            .map(|f| (f.spec.name.clone(), f.mode))
            .collect()
    }

    #[test]
    fn external_builds_check_the_named_features_before_rendering() {
        let dir = vendor_dir("release-gate");
        fs::write(
            dir.join("vendor.toml"),
            "schema = 1\nid = \"lunar\"\nname = \"t\"\nnamespace = \"\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = { spdx = \"GPL-2.0-only\" }\n",
        )
        .unwrap();
        let index = VendorIndex::from_dir(&dir).unwrap();
        let config = profile("features = [\"plain\"]");
        let channel = |external| {
            release::Target::Channel(release::SelectedChannel {
                name: "c".to_string(),
                external,
                template: "{name}".to_string(),
            })
        };
        let err = gate_named_features(&channel(true), &index, &config).unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "release.private_features"
        );
        assert!(err.to_string().contains("plain (vendor lunar)"), "{err}");
        let release = release::Target::Version("2026.10.1".parse().unwrap());
        assert!(gate_named_features(&release, &index, &config).is_err());
        gate_named_features(&channel(false), &index, &config).unwrap();
        // The planned features carry the same answer for the second check.
        let resolved = resolve(&dir, &config).0.unwrap().unwrap();
        assert_eq!(resolved.private.len(), 1);
        assert_eq!(resolved.private[0].id, "plain");
    }

    #[test]
    fn profiles_without_blocklist_input_do_not_touch_the_vendor_source() {
        let dir = vendor_dir("none");
        let (result, calls) = resolve(&dir, &profile(""));
        assert!(result.unwrap().is_none() && calls.is_empty());

        let (result, calls) = resolve(&dir, &profile("features = [\"plain\"]"));
        let resolved = result.unwrap().unwrap();
        assert!(resolved.not_loaded.is_empty());
        assert_eq!(calls, [["plain"]]);
        assert_eq!(
            feature_names(&resolved),
            [("plain".to_string(), FeatureMode::Builtin)]
        );
    }

    #[test]
    fn the_staged_view_holds_the_allow_directory_that_the_source_checks_read() {
        let dir = vendor_dir("allow");
        fs::create_dir_all(dir.join("allow")).unwrap();
        fs::write(dir.join("allow/unsafe.toml"), "").unwrap();
        let (result, calls) = resolve(&dir, &profile("features = [\"plain\"]"));
        let resolved = result.unwrap().unwrap();
        assert_eq!(calls, [["plain", "allow"]]);
        assert_eq!(
            resolved.view.repos()[0].vendors,
            [crate::allow::VendorAllow {
                id: "lunar".to_string(),
                dir: String::new(),
            }]
        );
        // Without the directory nothing more is staged.
        fs::remove_dir_all(dir.join("allow")).unwrap();
        let (_, calls) = resolve(&dir, &profile("features = [\"plain\"]"));
        assert_eq!(calls, [["plain"]]);
    }

    #[test]
    fn the_staged_view_holds_the_allow_directory_of_a_member_vendor() {
        let dir = vendor_dir("member-allow");
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}"
            )
        };
        fs::write(
            dir.join("vendor.toml"),
            vendor_toml("lunar", "", "members = [\"oems/x\"]\n"),
        )
        .unwrap();
        fs::create_dir_all(dir.join("oems/x/allow")).unwrap();
        fs::write(
            dir.join("oems/x/vendor.toml"),
            vendor_toml("lunar-x", "oems/x", "requires = [\"lunar\"]\n"),
        )
        .unwrap();
        fs::write(dir.join("oems/x/allow/unsafe.toml"), "").unwrap();
        let (result, calls) = resolve(&dir, &profile("features = [\"plain\"]"));
        let resolved = result.unwrap().unwrap();
        assert_eq!(calls, [["plain", "oems/x/allow"]]);
        assert_eq!(
            resolved.view.repos()[0].vendors,
            [("lunar", ""), ("lunar-x", "oems/x")].map(|(id, dir)| crate::allow::VendorAllow {
                id: id.to_string(),
                dir: dir.to_string(),
            })
        );
    }

    #[test]
    fn staged_member_features_derive_their_enable_symbols_from_the_index() {
        let dir = vendor_dir("member-symbol");
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}"
            )
        };
        fs::write(
            dir.join("vendor.toml"),
            vendor_toml("lunar", "", "members = [\"oems/x\"]\n"),
        )
        .unwrap();
        fs::create_dir_all(dir.join("oems/x")).unwrap();
        fs::write(
            dir.join("oems/x/vendor.toml"),
            vendor_toml("lunar-x", "oems/x", "requires = [\"lunar\"]\n"),
        )
        .unwrap();
        // Neither writes its enable symbol; the second requires the first.
        write_v2_feature(&dir, "oems/x/sched/demo", "");
        write_v2_feature(
            &dir,
            "oems/x/sched/user",
            "[relations]\nrequires = [\"oems/x/sched/demo\"]",
        );
        // The staged view holds only the paths staging asks for: no vendor.toml.
        let staged = dir.with_file_name("member-symbol-staged");
        let _ = fs::remove_dir_all(&staged);
        let mut copy = |index: &VendorIndex, names: &[String]| -> Result<vendor::Staged> {
            for name in names {
                let from = dir.join(name);
                if from.is_dir() {
                    vendor::copy_tree(&from, &staged.join(name))?;
                } else if from.is_file() {
                    fs::create_dir_all(staged.join(name).parent().unwrap())?;
                    fs::copy(&from, staged.join(name))?;
                }
            }
            Ok(staged_in(index, &staged))
        };
        let profile = profile("features = [\"oems/x/sched/demo\", \"oems/x/sched/user\"]");
        let resolved = resolve_features_with(
            &profile,
            &source(),
            &[],
            false,
            &embed::ModuleGroups::default(),
            &mut BuildHooks::None,
            &mut || VendorIndex::from_dir(&dir),
            &mut copy,
        )
        .unwrap()
        .unwrap();
        assert!(!staged.join("oems/x/vendor.toml").exists());
        let enable = |id: &str| {
            let feature = resolved.planned.iter().find(|f| f.spec.name == id).unwrap();
            let v2 = &feature.spec.v2;
            let option = v2.options.get("enable").unwrap();
            (option.symbol.clone(), option.spec.depends.clone())
        };
        assert_eq!(enable("oems/x/sched/demo").0, "LUNAR_X_SCHED_DEMO");
        let (symbol, depends) = enable("oems/x/sched/user");
        assert_eq!(symbol, "LUNAR_X_SCHED_USER");
        assert_eq!(depends.unwrap().all, ["LUNAR_X_SCHED_DEMO"]);
        fs::remove_dir_all(&staged).unwrap();
    }

    #[test]
    fn a_profile_block_list_enables_the_blocklist_feature() {
        if sandbox_skipped("a_profile_block_list_enables_the_blocklist_feature") {
            return;
        }
        let dir = vendor_dir("profile");
        let (result, calls) = resolve(
            &dir,
            &profile(
                "features = [\"plain\"]\n[modules]\nblock = [\"rdbg\"]\nblock_lists = [\"debug\"]",
            ),
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(
            calls,
            [
                vec!["plain".to_string()],
                vec!["plain".to_string(), BLOCKLIST.to_string()]
            ]
        );
        assert_eq!(
            feature_names(&resolved),
            [
                (BLOCKLIST.to_string(), FeatureMode::Builtin),
                ("plain".to_string(), FeatureMode::Builtin)
            ]
        );
        assert_eq!(resolved.not_loaded.names, ["qcom_cpufreq_hw", "rdbg"]);
        assert_eq!(
            resolved.not_loaded.sources["rdbg"],
            [
                "list:debug (plugin module-blocklist)",
                "profile (plugin module-blocklist)"
            ]
        );
        assert_eq!(resolved.not_loaded.logs["qcom_cpufreq_hw"], [BLOCKED_LOG]);
        assert_eq!(resolved.not_loaded.logs["rdbg"], [BLOCKED_LOG]);
        assert!(
            blocklist_lines(&resolved).contains(
                &"CONFIG_LUNAR_CORE_BLOCKLIST_NAMES=\"qcom_cpufreq_hw,rdbg\"".to_string()
            ),
            "{:?}",
            blocklist_lines(&resolved)
        );
    }

    #[test]
    fn the_embed_plugin_selects_the_consumer_of_lunar_built_groups() {
        if sandbox_skipped("the_embed_plugin_selects_the_consumer") {
            return;
        }
        let dir = vendor_dir("swap");
        declare_swap_plugin(&dir);
        let groups = lunar_groups(&["d-1"]);
        let (result, calls) = resolve_swap(&dir, &profile(""), &groups);
        let resolved = result.unwrap().unwrap();
        assert_eq!(calls, [[SWAP]]);
        assert_eq!(
            feature_names(&resolved),
            [(SWAP.to_string(), FeatureMode::Builtin)]
        );
        assert_eq!(resolved.embed_hooks, ["module-swap"]);

        let (result, _) = resolve_swap(
            &dir,
            &profile("features = [\"plain\"]\n[modules]\nblock = [\"rdbg\"]"),
            &groups,
        );
        let resolved = result.unwrap().unwrap();
        assert_eq!(
            feature_names(&resolved),
            [
                (BLOCKLIST.to_string(), FeatureMode::Builtin),
                (SWAP.to_string(), FeatureMode::Builtin),
                ("plain".to_string(), FeatureMode::Builtin),
            ]
        );

        // Written by the profile too: refused, only its plugin selects it.
        let written = profile(&format!("features = [\"{}\"]", SWAP));
        let (result, _) = resolve_swap(&dir, &written, &groups);
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("config.invalid"),
            "{err:#}"
        );
        let err = err.to_string();
        assert!(err.contains("E-PLUGIN-DIRECT"), "{err}");
    }

    #[test]
    fn lunar_built_groups_with_an_unsafe_key_stop_the_resolution() {
        // Refused before any hook, staging or vendor index read, so the
        // sandbox is not needed.
        let dir = vendor_dir("swap-unsafe");
        declare_swap_plugin(&dir);
        let mut unsafe_profile = crate::config::extends::parse(
            "name = \"p\"\nsource = \"android14-6.1\"\n[unsafe]\nforce_module_load = true\n",
        )
        .unwrap();
        crate::plugin::keys::check_profile_with(
            &mut unsafe_profile,
            &crate::plugin::keys::tests::force_load_registry(),
        )
        .unwrap();
        let (result, calls) = resolve_swap(&dir, &unsafe_profile, &lunar_groups(&["d-1"]));
        let err = result.expect_err("groups with an unsafe key are refused");
        assert_eq!(
            err.to_string(),
            "profile p: swapping modules cannot be combined with the unsafe key [unsafe] force_module_load (a build with an unsafe key never swaps module images)"
        );
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn only_a_device_brings_module_groups() {
        // Without a device the build has no group, so it never reaches
        // modgroup::prepare, which is what reads externals.
        assert!(device_group_dirs(None).is_empty());
        // Nor does the planning step call prepare (the externals fetch),
        // with or without a vendor index.
        let calls = std::cell::Cell::new(0);
        let mut prepare =
            |_: &VendorIndex, _: &[ResolvedGroup]| -> Result<Vec<modgroup::GroupJob>> {
                calls.set(calls.get() + 1);
                Ok(Vec::new())
            };
        assert!(
            vendor_group_jobs(None, &device_groups(None), &mut prepare)
                .unwrap()
                .is_empty()
        );
        let dir = vendor_dir("no-device-groups");
        let index = VendorIndex::from_dir(&dir).unwrap();
        vendor_group_jobs(Some(&index), &device_groups(None), &mut prepare).unwrap();
        assert_eq!(calls.get(), 0);
        // With groups it does.
        let group = ResolvedGroup {
            id: "g".to_string(),
            location: module_groups::GroupLocation {
                vendor_dir: Some("g".to_string()),
                ..module_groups::GroupLocation::default()
            },
            built_by: BuiltBy::Lunar,
            config: Vec::new(),
            exclude_modules: Vec::new(),
        };
        vendor_group_jobs(Some(&index), &[group], &mut prepare).unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_consumer_without_lunar_built_groups_is_an_error() {
        if sandbox_skipped("a_consumer_without_lunar_built_groups") {
            return;
        }
        let dir = vendor_dir("swap-without-groups");
        declare_swap_plugin(&dir);
        // A plan hook that selects the consumer without groups.
        swap_plugin_selects(&dir, &[SWAP]);
        let (result, _) = resolve(&dir, &profile("features = [\"plain\"]"));
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("embeds module blobs, but the profile's device selects no module group that lunar builds"),
            "{err}"
        );
        // Without groups and without the feature nothing changes.
        declare_swap_plugin(&dir);
        let (result, calls) = resolve(&dir, &profile("features = [\"plain\"]"));
        assert_eq!(feature_names(&result.unwrap().unwrap()).len(), 1);
        assert_eq!(calls, [["plain"]]);
    }

    #[test]
    fn lunar_built_groups_need_exactly_one_consumer() {
        if sandbox_skipped("lunar_built_groups_need_exactly_one_consumer") {
            return;
        }
        let dir = vendor_dir("swap-consumers");
        let groups = lunar_groups(&["d-1"]);
        // No plugin selects a consumer and the profile names none.
        let (result, _) = resolve_swap(&dir, &profile("features = [\"plain\"]"), &groups);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("the module groups groups/demo/wifi that lunar builds need a selected builtin feature with a blob directory in generated, and none is selected"),
            "{err}"
        );
        // A second feature with a blob directory, which names the plugin
        // too; the plugin selects both.
        declare_swap_plugin(&dir);
        swap_plugin_selects(&dir, &[SWAP, "x/blobs"]);
        write_v2_feature(&dir, "x/blobs", "plugin = \"module-swap\"\n");
        fs::copy(
            dir.join(SWAP).join("build.toml"),
            dir.join("x/blobs/build.toml"),
        )
        .unwrap();
        fs::rename(
            dir.join("x/blobs/blobs.c"),
            dir.join("x/blobs/module_swap.c"),
        )
        .unwrap();
        let (result, _) = resolve_swap(&dir, &profile("features = [\"plain\"]"), &groups);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("need exactly one selected feature with a blob directory, and core/module_swap, x/blobs declare one"),
            "{err}"
        );
    }

    /// A plugin `name` in `dir` with `hooks` whose plan hook selects
    /// `selects`.
    fn write_select_plugin(dir: &Path, name: &str, hooks: &str, selects: &str) -> PathBuf {
        let plugin = dir.join(name);
        let _ = fs::remove_dir_all(&plugin);
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\nhooks = {hooks}\npermission = \"sandbox\"\n\n[entry]\nexec = [\"select.py\"]\n"
            ),
        )
        .unwrap();
        let script = plugin.join("select.py");
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env python3\nimport json, os\nwith open(os.path.join(os.environ[\"LUNAR_PLUGIN_OUT\"], \"result.json\"), \"w\") as f:\n    json.dump({{\"schema_version\": 2, \"select\": [\"{selects}\"]}}, f)\n"
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        plugin
    }

    #[test]
    fn with_two_embed_plugins_of_one_vendor_one_shadowed_the_resolution_fails() {
        if sandbox_skipped("with_two_embed_plugins_of_one_vendor_one_shadowed") {
            return;
        }
        let dir = vendor_dir("two-embed-shadowed");
        declare_swap_plugin(&dir);
        // Vendor lunar declares a second embed plugin, gen-b, which x/gen
        // names.
        let manifest = dir.join("vendor.toml");
        let text = fs::read_to_string(&manifest).unwrap().replace(
            "plugins = [\"plugins/module-swap\"]",
            "plugins = [\"plugins/module-swap\", \"plugins/gen-b\"]",
        );
        fs::write(&manifest, text).unwrap();
        write_select_plugin(
            &dir.join("plugins"),
            "gen-b",
            "[\"plan\", \"embed\"]",
            "x/gen",
        );
        write_v2_feature(&dir, "x/gen", "plugin = \"gen-b\"\n");
        fs::write(
            dir.join("x/gen/build.toml"),
            "[flags]\ngenerated = [\"gen.h\"]\n",
        )
        .unwrap();
        let home = Home::new(dir.with_extension("home"));
        home.ensure().unwrap();
        // module-swap (A) runs as the vendor's; the project's gen-b
        // shadows the vendor's (B) and selects x/gen.
        let mut hooks = resolution_hooks(&home, &dir, false);
        if let BuildHooks::Given { plugins, .. } = &mut hooks {
            let project = write_select_plugin(
                &dir.with_extension("project"),
                "gen-b",
                "[\"plan\"]",
                "x/gen",
            );
            plugins.plugins.push(crate::plugin::hook::HookPlugin {
                plugin: crate::plugin::hook::testing::project_plugin(&project),
                problem: None,
            });
            plugins.shadowed.push(crate::plugin::vendor::Shadowed {
                name: "gen-b".to_string(),
                from: "vendor:lunar".to_string(),
                path: "plugins/gen-b".to_string(),
                by: PathBuf::from("/project/plugins/gen-b"),
            });
        }
        let (result, calls) = resolve_with(
            &dir,
            &profile(""),
            &lunar_groups(&["d-1"]),
            &mut hooks,
            &mut |_| {},
        );
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("build.embed_incomplete"),
            "{err:#}"
        );
        let err = format!("{err:#}");
        assert!(
            err.contains("x/gen names the embed plugin gen-b for its generated entries, and its embed plugin gen-b (plugins/gen-b) is shadowed by the project's plugin at /project/plugins/gen-b"),
            "{err}"
        );
        // Both were planned: the one of A found does not cover B.
        assert!(
            calls
                .iter()
                .any(|c| c.contains(&SWAP.to_string()) && c.contains(&"x/gen".to_string())),
            "{calls:?}"
        );
        assert!(!err.contains("module-swap"), "{err}");
    }

    #[test]
    fn a_staged_bound_feature_that_differs_from_the_indexed_text_fails() {
        if sandbox_skipped("a_staged_bound_feature_that_differs") {
            return;
        }
        // Only `generated` of build.toml, or only the manifest.toml, of the
        // selected core/module_swap changes once it is staged.
        for (file, from, to) in [
            (
                "build.toml",
                "\"generated_table.h\"]",
                "\"generated_other.h\"]",
            ),
            (
                "manifest.toml",
                "plugin = \"module-swap\"\n",
                "plugin = \"module-swap\"\n# edited after indexing\n",
            ),
        ] {
            let dir = vendor_dir(&format!("staged-{}", file.replace('.', "-")));
            declare_swap_plugin(&dir);
            let home = Home::new(dir.with_extension("home"));
            home.ensure().unwrap();
            let mut hooks = resolution_hooks(&home, &dir, false);
            let path = dir.join(SWAP).join(file);
            assert!(fs::read_to_string(&path).unwrap().contains(from));
            let mut edit = |names: &[String]| {
                if names.iter().any(|n| n == SWAP) {
                    let text = fs::read_to_string(&path).unwrap();
                    fs::write(&path, text.replacen(from, to, 1)).unwrap();
                }
            };
            let (result, _) = resolve_with(
                &dir,
                &profile(""),
                &lunar_groups(&["d-1"]),
                &mut hooks,
                &mut edit,
            );
            let err = result.unwrap_err();
            assert_eq!(
                crate::infra::error::explicit_code(&err),
                Some("plugin.hook_failed"),
                "{file}: {err:#}"
            );
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!("feature {SWAP}: the staged "))
                    && err.contains(file)
                    && err.contains("differs from the one lunar indexed"),
                "{file}: {err}"
            );
        }
    }

    #[test]
    fn a_shadowed_embed_plugin_of_the_consumer_is_an_error() {
        if sandbox_skipped("a_shadowed_embed_plugin_of_the_consumer") {
            return;
        }
        let dir = vendor_dir("swap-shadowed");
        declare_swap_plugin(&dir);
        // The project's plugin module-swap selects the consumer.
        let (result, _) = resolve_hooked(&dir, &profile(""), &lunar_groups(&["d-1"]), true);
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("build.embed_incomplete"),
            "{err:#}"
        );
        let err = format!("{err:#}");
        assert!(
            err.contains("core/module_swap names the embed plugin module-swap for its generated entries, and its embed plugin module-swap (plugins/module-swap) is shadowed by the project's plugin at /project/plugins/module-swap"),
            "{err}"
        );
        // A vendor that does not declare the plugin its feature names: the
        // binding is refused before any embed lookup.
        let dir = vendor_dir("swap-no-plugin");
        let (result, _) = resolve_hooked(&dir, &profile(""), &lunar_groups(&["d-1"]), true);
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("E-PLUGIN-REF")
                && err.contains("plugin module-swap is not a plugin of vendor lunar, which owns core/module_swap"),
            "{err}"
        );
    }

    #[test]
    fn an_embed_plugin_runs_only_for_a_selected_generated_feature() {
        if sandbox_skipped("an_embed_plugin_runs_only_for_a_selected_generated_feature") {
            return;
        }
        let dir = vendor_dir("swap-unrelated");
        declare_swap_plugin(&dir);
        let (result, _) = resolve_swap(
            &dir,
            &profile("features = [\"plain\"]"),
            &embed::ModuleGroups::default(),
        );
        assert!(result.unwrap().unwrap().embed_hooks.is_empty());
    }

    #[test]
    fn an_indexed_group_belongs_to_the_vendor_that_owns_its_directory() {
        let dir = vendor_dir("indexed-group");
        declare_swap_plugin(&dir);
        let index = VendorIndex::from_dir(&dir).unwrap();
        let mut groups = lunar_groups(&["d-1"]);
        groups.groups.push(ResolvedGroup {
            id: "groups/bt".to_string(),
            location: module_groups::GroupLocation {
                vendor_dir: Some("groups/bt".to_string()),
                ..module_groups::GroupLocation::default()
            },
            built_by: BuiltBy::Lunar,
            config: Vec::new(),
            exclude_modules: Vec::new(),
        });
        let vendors: Vec<(String, String)> = groups
            .hook_groups(&index)
            .into_iter()
            .map(|g| (g.id, g.vendor))
            .collect();
        assert_eq!(
            vendors,
            [
                ("groups/demo/wifi".to_string(), "qcom".to_string()),
                ("groups/bt".to_string(), "lunar".to_string()),
            ]
        );
    }

    #[test]
    fn only_block_without_features_still_stages_and_enables_the_feature() {
        if sandbox_skipped("only_block_without_features") {
            return;
        }
        let dir = vendor_dir("block-only");
        let (result, calls) = resolve(&dir, &profile("[modules]\nblock = [\"a-b\"]"));
        let resolved = result.unwrap().unwrap();
        // The plan hook selects the feature before the first plan: no
        // feature but the selected one is ever staged.
        assert_eq!(calls, [[BLOCKLIST]]);
        assert_eq!(resolved.not_loaded.names, ["a_b"]);
        assert_eq!(
            feature_names(&resolved),
            [(BLOCKLIST.to_string(), FeatureMode::Builtin)]
        );
    }

    #[test]
    fn builtin_features_contribute_replaces_modules_and_module_features_do_not() {
        if sandbox_skipped("builtin_features_contribute_replaces_modules") {
            return;
        }
        let dir = vendor_dir("replaces");
        let (result, _) = resolve(&dir, &profile("features = [\"cpufreq\"]"));
        let resolved = result.unwrap().unwrap();
        assert_eq!(resolved.not_loaded.names, ["qcom_cpufreq_hw"]);
        assert_eq!(
            resolved.not_loaded.sources["qcom_cpufreq_hw"],
            ["feature:cpufreq (plugin module-blocklist)"]
        );
        assert_eq!(feature_names(&resolved).len(), 2);

        let (result, calls) = resolve(
            &dir,
            &profile("features = [{ name = \"cpufreq\", mode = \"module\" }]"),
        );
        let resolved = result.unwrap().unwrap();
        assert!(resolved.not_loaded.is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(feature_names(&resolved).len(), 1);
    }

    #[test]
    fn plan_hook_selections_go_first_and_delay_no_feature() {
        if sandbox_skipped("plan_hook_selections_go_first_and_delay_no_feature") {
            return;
        }
        let dir = vendor_dir("selections-first");
        write_feature(
            &dir,
            "consumer",
            &format!("[relations]\noptional = [\"{BLOCKLIST}\"]\n"),
            "[\"builtin\", \"module\"]",
        );
        let (result, _) = resolve(
            &dir,
            &profile("features = [\"consumer\", \"plain\"]\n[modules]\nblock = [\"rdbg\"]"),
        );
        assert_eq!(
            feature_names(&result.unwrap().unwrap()),
            [
                (BLOCKLIST.to_string(), FeatureMode::Builtin),
                ("consumer".to_string(), FeatureMode::Builtin),
                ("plain".to_string(), FeatureMode::Builtin),
            ]
        );
    }

    /// A device's module group, as the merge of the device layers gives it,
    /// with `config` written in the SoC layer.
    fn layer_group(config: &[(&str, &str)]) -> Vec<ResolvedGroup> {
        let origin = crate::config::device::Origin {
            layer: crate::config::device::Layer::Soc,
            file: "boards/soc/v/s.toml".to_string(),
        };
        let group = module_groups::LayerGroup {
            id: "groups/v/soc".to_string(),
            config: config
                .iter()
                .map(|(key, value)| module_groups::LayerGroupValue {
                    key: key.to_string(),
                    value: value.to_string(),
                    line: Some(7),
                })
                .collect(),
        };
        let sources = [(
            ("groups/v/soc".to_string(), "android14-6.1".to_string()),
            module_groups::SourceGroup {
                vendor: "v".to_string(),
                path: "soc".to_string(),
                commit: "c".repeat(40),
                builder: module_groups::BuiltBy::Scripts,
                lock_mismatch: None,
            },
        )]
        .into();
        let (groups, problems) = module_groups::merge(
            &[(&origin, std::slice::from_ref(&group))],
            "android14-6.1",
            Ok(&sources),
            &[],
        );
        assert!(problems.is_empty(), "{problems:?}");
        groups
    }

    #[test]
    fn builtin_features_exclude_the_modules_they_replace_from_the_module_groups() {
        let dir = vendor_dir("module-group-excludes");
        let with_groups = |features: &str| {
            let mut p = profile(features);
            p.layer_module_groups = layer_group(&[]);
            p
        };
        let (result, _) = resolve(&dir, &with_groups("features = [\"cpufreq\"]"));
        let groups = result.unwrap().unwrap().module_groups;
        let excluded: Vec<_> = groups[0]
            .exclude_modules
            .iter()
            .map(|e| {
                (
                    e.module.as_str(),
                    e.origin.layer.as_str(),
                    e.origin.file.as_str(),
                )
            })
            .collect();
        assert_eq!(
            excluded,
            [("qcom-cpufreq-hw", "feature", "cpufreq/manifest.toml")]
        );
        let (result, _) = resolve(
            &dir,
            &with_groups("features = [{ name = \"cpufreq\", mode = \"module\" }]"),
        );
        assert!(
            result.unwrap().unwrap().module_groups[0]
                .exclude_modules
                .is_empty()
        );
        // Without groups there is nothing to exclude from.
        let (result, _) = resolve(&dir, &profile("features = [\"cpufreq\"]"));
        assert!(result.unwrap().unwrap().module_groups.is_empty());
    }

    const WALT_GROUP_CONFIG: &str =
        "[integrate]\nmodule_group_config = { CONFIG_SCHED_WALT = \"y\" }\n";

    #[test]
    fn selected_features_give_every_module_group_their_config() {
        let dir = vendor_dir("module-group-config");
        write_v2_feature(&dir, "kernel/walt", WALT_GROUP_CONFIG);
        let with_groups = |features: &str, config: &[(&str, &str)]| {
            let mut p = profile(features);
            p.layer_module_groups = layer_group(config);
            p
        };
        // Selected: the group gets the value, from the feature's manifest.
        let (result, _) = resolve(&dir, &with_groups("features = [\"kernel/walt\"]", &[]));
        let groups = result.unwrap().unwrap().module_groups;
        let values: Vec<_> = groups[0]
            .config
            .iter()
            .map(|v| {
                (
                    v.key.as_str(),
                    v.value.as_str(),
                    v.origin.layer.as_str(),
                    v.origin.file.as_str(),
                    v.line,
                )
            })
            .collect();
        assert_eq!(
            values,
            [(
                "CONFIG_SCHED_WALT",
                "y",
                "feature",
                "kernel/walt/manifest.toml",
                Some(3)
            )]
        );
        // Not selected: the group has no such key.
        let (result, _) = resolve(&dir, &with_groups("features = [\"plain\"]", &[]));
        assert!(result.unwrap().unwrap().module_groups[0].config.is_empty());
        // The same value as a layer's is no conflict.
        let same = with_groups(
            "features = [\"kernel/walt\"]",
            &[("CONFIG_SCHED_WALT", "y")],
        );
        let (result, _) = resolve(&dir, &same);
        assert_eq!(
            result.unwrap().unwrap().module_groups[0].config[0]
                .origin
                .layer,
            "soc"
        );
        // A layer that writes another value while the feature is selected.
        let other = with_groups(
            "features = [\"kernel/walt\"]",
            &[("CONFIG_SCHED_WALT", "n")],
        );
        let (result, _) = resolve(&dir, &other);
        let err = result.unwrap_err();
        let config = err.downcast_ref::<ConfigError>().unwrap();
        assert_eq!(config.details.code, Some(module_groups::CONFLICT));
        assert_eq!(
            config.problems,
            [
                "module_groups.conflict: feature kernel/walt sets CONFIG_SCHED_WALT=y for module group groups/v/soc (kernel/walt/manifest.toml:3), but soc (boards/soc/v/s.toml:7) sets CONFIG_SCHED_WALT=n"
            ]
        );
        // Without module groups the value is not used.
        let (result, _) = resolve(&dir, &profile("features = [\"kernel/walt\"]"));
        assert!(result.unwrap().unwrap().module_groups.is_empty());
    }

    #[test]
    fn module_group_config_keys_and_values_are_checked() {
        let dir = vendor_dir("module-group-config-checked");
        write_v2_feature(
            &dir,
            "kernel/walt",
            "[integrate]\nmodule_group_config = { SCHED_WALT = \"y\", CONFIG_X = \"y\\nCONFIG_Y=y\" }\n",
        );
        let (result, calls) = resolve(&dir, &profile("features = [\"kernel/walt\"]"));
        assert!(calls.is_empty());
        assert_eq!(
            result.unwrap_err().to_string(),
            "2 configuration problems:\n  - profile p: E-TYPE error kernel/walt/manifest.toml:3 integrate.module_group_config.CONFIG_X: the value must not contain a newline or another control character\n  - profile p: E-TYPE error kernel/walt/manifest.toml:3 integrate.module_group_config key \"SCHED_WALT\" must be CONFIG_ followed by upper-case letters, digits and '_'"
        );
    }

    /// A minimal v2 feature that passes the checks: one bool option, one
    /// object, one source.
    fn write_v2_feature(dir: &Path, id: &str, extra: &str) {
        let feature = dir.join(id);
        fs::create_dir_all(&feature).unwrap();
        let name = id.rsplit('/').next().unwrap();
        let files = [
            (
                "manifest.toml".to_string(),
                format!(
                    "name = \"{name}\"\n{extra}\n[origin]\nkind = \"original\"\n\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n\n[preset]\nenable = true\n"
                ),
            ),
            ("config.toml".to_string(), "[enable]\n".to_string()),
            (
                "README.md".to_string(),
                "# Fixture\n\nA fixture.\n".to_string(),
            ),
            // The one object is derived from the directory and the source.
            ("build.toml".to_string(), String::new()),
            (
                format!("{name}.c"),
                "// SPDX-License-Identifier: GPL-2.0\n".to_string(),
            ),
        ];
        for (file, text) in files {
            fs::write(feature.join(file), text).unwrap();
        }
    }

    #[test]
    fn selected_v2_features_are_checked_before_anything_is_exported() {
        let dir = vendor_dir("v2-checks");
        write_v2_feature(&dir, "mm/good", "");
        write_v2_feature(&dir, "mm/bad", "");
        fs::write(dir.join("mm/bad/README.md"), "# Fixture\n\nA fixture.\n").unwrap();
        fs::write(
            dir.join("mm/bad/config.toml"),
            "[enable]\ndepends = { all = [\"missing\"] }\n",
        )
        .unwrap();
        let (result, calls) = resolve(&dir, &profile("features = [\"mm/bad\", \"plain\"]"));
        let err = result.unwrap_err().to_string();
        assert!(calls.is_empty());
        assert_eq!(
            err,
            "profile p: E-REF error mm/bad/config.toml:1 enable.depends: missing is not a key of config.toml"
        );
        // A v2 feature that passes the checks is exported and planned.
        let (result, calls) = resolve(&dir, &profile("features = [\"mm/good\"]"));
        assert_eq!(calls.len(), 1);
        let resolved = result.unwrap().unwrap();
        assert_eq!(
            feature_names(&resolved),
            [("mm/good".to_string(), FeatureMode::Builtin)]
        );
        assert_eq!(
            resolved.planned[0].spec.config_lines(),
            ["CONFIG_LUNAR_MM_GOOD=y"]
        );
    }

    #[test]
    fn check_problems_of_selected_features_name_the_first_place() {
        let mut first = Problem::new("E-REL", Some("a"), "a/manifest.toml", "bad");
        first.line = Some(7);
        let second = Problem::new("E-REL", Some("b"), "b/manifest.toml", "worse");
        let err = problems_error(&profile(""), &[&first, &second]);
        assert_eq!(
            err.details.at_ref().map(String::as_str),
            Some("a/manifest.toml:7")
        );
        assert_eq!(
            err.problems,
            [
                "profile p: E-REL error a/manifest.toml:7 bad",
                "profile p: E-REL error b/manifest.toml worse"
            ]
        );
    }

    #[test]
    fn names_resolve_through_the_index_before_anything_is_exported() {
        let dir = vendor_dir("aliases");
        for id in ["fs/f2fs/demo_prio", "fs/erofs/demo_stats"] {
            write_v2_feature(&dir, id, "aliases = [\"old_fs\"]\n");
        }
        fs::create_dir_all(dir.join("mm/broken")).unwrap();
        fs::write(dir.join("mm/broken/manifest.toml"), "schema = [\n").unwrap();

        // An old name is an error before anything is exported, with the
        // fix for aliases.
        let (result, calls) = resolve(&dir, &profile("features = [\"plain\", \"old_fs\"]"));
        assert!(calls.is_empty());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("old_fs is an old name (alias)"));
        assert_eq!(
            crate::infra::error::error_report(&err).hint.as_deref(),
            Some("replace feature aliases with their IDs in the profile")
        );
        // v1 and v2 features mix in one selection.
        let (result, calls) = resolve(
            &dir,
            &profile("features = [\"plain\", \"fs/erofs/demo_stats\", \"fs/f2fs/demo_prio\"]"),
        );
        assert_eq!(
            calls,
            [["plain", "fs/erofs/demo_stats", "fs/f2fs/demo_prio"]]
        );
        let resolved = result.unwrap().unwrap();
        let names: Vec<String> = feature_names(&resolved).into_iter().map(|f| f.0).collect();
        assert_eq!(names, ["plain", "fs/erofs/demo_stats", "fs/f2fs/demo_prio"]);

        let (result, calls) = resolve(&dir, &profile("features = [\"plian\", \"mm/nope\"]"));
        let err = result.unwrap_err().to_string();
        assert!(calls.is_empty());
        assert!(
            err.contains(
                "profile p: feature plian does not exist in the vendor source (did you mean plain?"
            ),
            "{err}"
        );
        assert!(
            err.contains("profile p: feature mm/nope does not exist"),
            "{err}"
        );

        let (result, calls) = resolve(&dir, &profile("features = [\"mm/broken\"]"));
        let err = result.unwrap_err().to_string();
        assert!(calls.is_empty());
        assert!(
            err.starts_with("profile p: E-PARSE error mm/broken/manifest.toml:"),
            "{err}"
        );

        // An unrelated broken manifest does not stop a build of v1 features.
        let (result, _) = resolve(&dir, &profile("features = [\"plain\"]"));
        let resolved = result.unwrap().unwrap();
        assert!(resolved.warnings.is_empty());
    }

    #[test]
    fn aliases_in_profiles_are_errors() {
        let dir = vendor_dir("alias-refs");
        for id in ["b/two", "a/one"] {
            fs::create_dir_all(dir.join(id)).unwrap();
            fs::write(dir.join(id).join("manifest.toml"), "aliases = [\"old\"]\n").unwrap();
        }
        let index = VendorIndex::from_dir(&dir).unwrap();
        let refs = |name: &str| {
            [
                FeatureRef {
                    name: name.to_string(),
                    mode: FeatureMode::Module,
                },
                FeatureRef {
                    name: "plain".to_string(),
                    mode: FeatureMode::Builtin,
                },
            ]
        };
        let err = resolve_refs(&index, &refs("old")).unwrap_err().to_string();
        assert!(
            err.contains(
                "feature name old is an old name (alias) of a/one, b/two; profiles must use the IDs"
            ),
            "{err}"
        );
        let (resolved, warnings) = resolve_refs(&index, &refs("a/one")).unwrap();
        assert_eq!(
            resolved
                .iter()
                .map(|r| (r.name.as_str(), r.mode))
                .collect::<Vec<_>>(),
            [
                ("a/one", FeatureMode::Module),
                ("plain", FeatureMode::Builtin)
            ]
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn an_explicit_blocklist_feature_is_not_staged_twice() {
        if sandbox_skipped("an_explicit_blocklist_feature_is_not_staged_twice") {
            return;
        }
        let dir = vendor_dir("explicit");
        let (result, calls) = resolve(
            &dir,
            &profile("features = [\"core/blocklist\"]\n[modules]\nblock = [\"x\"]"),
        );
        assert_eq!(result.unwrap().unwrap().not_loaded.names, ["x"]);
        assert_eq!(calls.len(), 1);
    }

    /// The relation-header fixture in `dir`: consumer, optional on opt and
    /// after ordered and selected, each of which installs a header; the
    /// manifest.toml of ordered starts with `ordered`.
    fn write_relation_headers(dir: &Path, ordered: &str) {
        write_v2_feature(
            dir,
            "consumer",
            "[relations]\noptional = [\"opt\"]\nafter = [\"ordered\", \"selected\"]\n",
        );
        for name in ["opt", "ordered", "selected", "transitive", "layer_only"] {
            let relation = match name {
                "opt" => "[relations]\nafter = [\"transitive\"]\n",
                "ordered" => ordered,
                _ => "",
            };
            write_v2_feature(
                dir,
                name,
                &format!(
                    "{relation}[integrate.headers]\n\"include/lunar/{name}.h\" = \"{name}.h\"\n"
                ),
            );
            fs::write(
                dir.join(name).join(format!("{name}.h")),
                "/* SPDX-License-Identifier: GPL-2.0 */\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn a_staged_unselected_header_provider_that_differs_from_the_indexed_text_fails() {
        if sandbox_skipped("a_staged_unselected_header_provider_that_differs") {
            return;
        }
        // ordered names module-swap and stays out of the plan; only the
        // destination of its header changes once it is staged.
        let dir = vendor_dir("relation-headers-staged");
        declare_swap_plugin(&dir);
        write_relation_headers(&dir, "plugin = \"module-swap\"\n");
        let home = Home::new(dir.with_extension("home"));
        home.ensure().unwrap();
        let mut hooks = resolution_hooks(&home, &dir, false);
        let path = dir.join("ordered/manifest.toml");
        let mut edit = |names: &[String]| {
            if names.iter().any(|n| n == "ordered/manifest.toml") {
                let text = fs::read_to_string(&path).unwrap();
                fs::write(&path, text.replace("lunar/ordered.h", "lunar/other.h")).unwrap();
            }
        };
        let (result, calls) = resolve_with(
            &dir,
            &profile("features = [\"consumer\"]"),
            &embed::ModuleGroups::default(),
            &mut hooks,
            &mut edit,
        );
        assert!(
            calls
                .iter()
                .any(|c| c.iter().any(|n| n == "ordered/manifest.toml")),
            "{calls:?}"
        );
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.hook_failed"),
            "{err:#}"
        );
        let err = format!("{err:#}");
        assert!(
            err.contains("feature ordered: the staged ordered/manifest.toml differs from the one lunar indexed"),
            "{err}"
        );
    }

    #[test]
    fn a_staged_selected_feature_that_gains_a_binding_fails_before_planning() {
        if sandbox_skipped("a_staged_selected_feature_that_gains_a_binding") {
            return;
        }
        // plain names no plugin when lunar indexes it, so the profile may
        // name it; its staged copy names module-swap, which the vendor
        // declares.
        let dir = vendor_dir("staged-gains-binding");
        declare_swap_plugin(&dir);
        let home = Home::new(dir.with_extension("home"));
        home.ensure().unwrap();
        let mut hooks = resolution_hooks(&home, &dir, false);
        let path = dir.join("plain/manifest.toml");
        let mut edit = |names: &[String]| {
            if names.iter().any(|n| n == "plain") {
                let text = fs::read_to_string(&path).unwrap();
                fs::write(&path, format!("plugin = \"module-swap\"\n{text}")).unwrap();
            }
        };
        let (result, _) = resolve_with(
            &dir,
            &profile("features = [\"plain\"]"),
            &embed::ModuleGroups::default(),
            &mut hooks,
            &mut edit,
        );
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("plugin.hook_failed"),
            "{err:#}"
        );
        let err = format!("{err:#}");
        assert!(
            err.contains(
                "feature plain: the staged plain/manifest.toml differs from the one lunar indexed"
            ),
            "{err}"
        );
    }

    #[test]
    fn relation_headers_export_only_direct_targets_header_files_and_metadata() {
        let dir = vendor_dir("relation-headers");
        write_relation_headers(&dir, "");
        let mut profile = profile("features = [\"consumer\", \"selected\"]");
        profile
            .layer_relations
            .push(crate::config::device::ResolvedRelations {
                feature: "consumer".to_string(),
                relations: crate::config::device::FeatureRelations {
                    conflicts: vec!["layer_only".to_string()],
                    ..Default::default()
                },
                origin: crate::config::device::Origin {
                    layer: crate::config::device::Layer::Oem,
                    file: "oem.toml".to_string(),
                },
            });
        let (result, calls) = resolve(&dir, &profile);
        assert_eq!(
            feature_names(&result.unwrap().unwrap()),
            [
                ("selected".to_string(), FeatureMode::Builtin),
                ("consumer".to_string(), FeatureMode::Builtin)
            ]
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            [
                "consumer",
                "selected",
                "opt/config.toml",
                "opt/build.toml",
                "opt/manifest.toml",
                "opt/opt.h",
                "ordered/build.toml",
                "ordered/manifest.toml",
                "ordered/ordered.h",
            ]
        );
    }

    #[test]
    fn an_explicit_blocklist_feature_with_no_names_is_an_error() {
        if sandbox_skipped("an_explicit_blocklist_feature_with_no_names_is_an_error") {
            return;
        }
        let dir = vendor_dir("explicit-empty");
        let (result, _) = resolve(&dir, &profile("features = [\"core/blocklist\"]"));
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("core/blocklist is enabled but the kernel blocklist is empty"),
            "{err}"
        );
    }

    #[test]
    fn unknown_lists_and_conflicts_with_built_modules_are_errors() {
        if sandbox_skipped("unknown_lists_and_conflicts_with_built_modules_are_errors") {
            return;
        }
        let dir = vendor_dir("errors");
        let (result, _) = resolve(&dir, &profile("[modules]\nblock_lists = [\"missing\"]"));
        let err = result.unwrap_err().to_string();
        assert!(err.contains("blocklists/missing.toml"), "{err}");

        let (result, _) = resolve(
            &dir,
            &profile(
                "features = [{ name = \"plain\", mode = \"module\" }]\n[modules]\nblock = [\"plain\"]",
            ),
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("module plain (profile (plugin module-blocklist)) not to load")
                && err.contains("feature plain builds it as a module"),
            "{err}"
        );
    }

    #[test]
    fn the_names_option_is_part_of_the_asserted_configuration() {
        if sandbox_skipped("the_names_option_is_part_of_the_asserted_configuration") {
            return;
        }
        let dir = vendor_dir("asserted-provider");
        let (result, _) = resolve(&dir, &profile("[modules]\nblock = [\"rdbg\", \"a-b\"]"));
        let resolved = result.unwrap().unwrap();
        let symbol = "CONFIG_LUNAR_CORE_BLOCKLIST_NAMES";
        let text = feature::config_fragment(&resolved.planned, &[])
            .unwrap()
            .text;
        assert!(text.contains(&format!("{symbol}=\"a_b,rdbg\"\n")), "{text}");
        let requested = kconfig::parse_fragment(&text);
        let normal: String = text
            .lines()
            .filter(|line| !line.starts_with(symbol))
            .map(|line| format!("{line}\n"))
            .collect();
        let good = format!("{normal}{symbol}=\"a_b,rdbg\"\n");
        assert!(
            kconfig::assert_requested(&requested, &good)
                .iter()
                .all(|a| a.ok)
        );
        let changed = good.replace("a_b,rdbg", "rdbg");
        let failed: Vec<_> = kconfig::assert_requested(&requested, &changed)
            .into_iter()
            .filter(|a| !a.ok)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].symbol, symbol);
        assert_eq!(failed[0].expected, "\"a_b,rdbg\"");
        let missing = kconfig::assert_requested(&requested, &normal);
        assert_eq!(missing.iter().filter(|a| !a.ok).count(), 1);
    }

    #[test]
    fn a_profile_and_a_plugin_cannot_set_one_option() {
        if sandbox_skipped("a_profile_and_a_plugin_cannot_set_one_option") {
            return;
        }
        let dir = vendor_dir("one-option");
        let (result, _) = resolve(
            &dir,
            &profile(
                "[features]\n\"core/blocklist\" = { config = { names = \"x\" } }\n[modules]\nblock = [\"rdbg\"]",
            ),
        );
        let err = result.unwrap_err();
        assert_eq!(
            crate::infra::error::error_report(&err).code,
            "config.invalid"
        );
        let text = err.to_string();
        assert!(
            text.contains("option names of feature core/blocklist is set both by the features entry of core/blocklist")
                && text.contains("by plugin module-blocklist (project)"),
            "{text}"
        );
    }

    #[test]
    fn build_json_records_what_the_hooks_expect_and_record() {
        let mut record = serde_json::to_value(BuildExpect {
            modules_not_loaded: ModulesNotLoaded {
                names: vec!["rdbg".to_string()],
                sources: [("rdbg".to_string(), vec!["profile (plugin p)".to_string()])].into(),
                logs: [("rdbg".to_string(), vec![BLOCKED_LOG.to_string()])].into(),
            },
        })
        .unwrap();
        assert_eq!(
            record,
            serde_json::json!({"modules_not_loaded": {
                "names": ["rdbg"],
                "sources": {"rdbg": ["profile (plugin p)"]},
                "logs": {"rdbg": [BLOCKED_LOG]},
            }})
        );
        record["modules_not_loaded"] = serde_json::json!({});
        assert_eq!(
            serde_json::from_value::<BuildExpect>(record).unwrap(),
            BuildExpect::default()
        );
    }
}
