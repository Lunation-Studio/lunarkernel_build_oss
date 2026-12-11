// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::build::embed::{self, EmbedJob, EmbedPluginRecord, EmbeddedRecord};
use crate::build::facts::FeatureFacts;
use crate::build::feature::{self, FeatureJob, IntegrationRecord, ModuleSource, PatchRecord};
use crate::build::inspect;
use crate::build::kconfig::{self, Assertion, Requested};
use crate::build::modgroup;
use crate::build::{levels, stock_symbols};
use crate::config::{FeatureMode, RustSpec, Source, trust};
use crate::device::modules;
use crate::device::verify::LoadedSet;
use crate::infra::error::ErrorDetails;
use crate::infra::exec;
use crate::infra::home::Home;
use crate::infra::progress::{self, Verb};
use crate::infra::runner::{Mounts, RunOutcome, RunSpec, Runner, RunnerKind, View};
use crate::kmi;
use crate::kmi::modcheck;
use crate::kmi::pins::Pins;
use crate::plugin::embed::{EmbedOutput, SignedModule};
use crate::plugin::inspect_record::{IMAGE, InspectCounts};
use crate::source::content;
use crate::source::fetch;
use crate::tool::template;
use lunar_plugin_api::inspect::InspectMode;

mod kernel_types;
pub use kernel_types::BlessedFile;
use kernel_types::KernelTypes;

pub const KEYS_DIR: &str = "keys";
pub const KEY_FILE: &str = "signing_key.pem";
pub const KEY_GENKEY: &str = "x509.genkey";
pub const KEY_CMD: &str = "signing_key.pem.cmd";
pub const CCACHE_MARKER: &str = "---lunar-stats---";
pub const HOST_CCACHE_NAMESPACE: &str = "host-prefix-map-2";

const KEY_RELATIVE_OUT: &str = "certs";
const KEY_CMD_NAME: &str = ".signing_key.pem.cmd";
const FRAGMENT_DIR: &str = "lunar-fragments";
const RSS_FILE: &str = "rss.json";
const OPTIONAL_DIST_FILES: &[&str] = &["modules.builtin", "modules.builtin.modinfo"];
const MERGE_CONFIG: &str = "scripts/kconfig/merge_config.sh";
const MIN_JOBS_FOR_RETRY: u32 = 2;
const MODULES_WORK_DIR: &str = "mod";
const MODGROUP_WORK_DIR: &str = "modgroup";
const MODULE_SYMVERS: &str = "Module.symvers";
/// The symbol versions of the image that `make Image` writes.
const VMLINUX_SYMVERS: &str = "vmlinux.symvers";
/// The directory of a staged module feature that holds the `Module.symvers`
/// of its stock providers, from the stock module set.
const STOCK_SYMVERS_DIR: &str = "stock-symvers";
const MODPOST: &str = "scripts/mod/modpost";
const SIGN_FILE: &str = "scripts/sign-file";
const SIGNING_PEM: &str = "certs/signing_key.pem";
const SIGNING_X509: &str = "certs/signing_key.x509";

pub struct Env<'a> {
    pub home: &'a Home,
    pub runner: &'a Runner,
}

#[derive(Debug, Clone)]
pub struct Fragment {
    pub name: String,
    pub text: String,
    /// Where the value of a `CONFIG_` symbol of the fragment is written
    /// (`file:line`, `file` when the line is not known, `feature <id>`, or
    /// only the kind of a line the build adds), for the message of a
    /// failed `.config` assertion. A symbol not here is named by the
    /// fragment.
    pub origins: BTreeMap<String, String>,
}

/// The lines of the failed `.config` assertions, each with where the
/// requested value comes from: the last fragment that writes the symbol,
/// as the build applies them.
fn failed_assertions(failed: &[&Assertion], fragments: &[Fragment]) -> Vec<String> {
    let mut origins: BTreeMap<String, String> = BTreeMap::new();
    for fragment in fragments {
        for request in kconfig::parse_fragment(&fragment.text) {
            let origin = fragment
                .origins
                .get(&request.symbol)
                .cloned()
                .unwrap_or_else(|| format!("fragment {}", fragment.name));
            origins.insert(request.symbol, origin);
        }
    }
    failed
        .iter()
        .map(|a| {
            let from = origins
                .get(&a.symbol)
                .map(|o| format!(" (from {o})"))
                .unwrap_or_default();
            format!(
                "  {}: requested {}, found {}{from}",
                a.symbol, a.expected, a.actual
            )
        })
        .collect()
}

/// The checks of the final `.config` after configuration: every
/// requested value took effect, and `CONFIG_MODULE_FORCE_LOAD` is set
/// exactly when an unsafe key that ignores module versions is on. The
/// assertions go into the build record.
fn check_final_config(
    requested: &[Requested],
    final_config: &str,
    fragments: &[Fragment],
    unsafe_keys: &[crate::plugin::keys::UnsafeKey],
) -> Result<Vec<Assertion>> {
    let assertions = kconfig::assert_requested(requested, final_config);
    let failed: Vec<&Assertion> = assertions.iter().filter(|a| !a.ok).collect();
    if !failed.is_empty() {
        let list = failed_assertions(&failed, fragments);
        bail!(
            "{} requested configuration options did not take effect:\n{}",
            failed.len(),
            list.join("\n")
        );
    }
    crate::plugin::keys::check_force_load(final_config, unsafe_keys)?;
    Ok(assertions)
}

#[derive(Debug, Clone)]
pub struct CcacheSetup {
    pub dir: PathBuf,
    pub max_size: String,
}

#[derive(Debug, Clone)]
pub struct Job<'a> {
    pub id: String,
    pub rerun: Vec<String>,
    pub source: &'a Source,
    pub tag: String,
    pub commit: String,
    pub source_date_epoch: i64,
    pub timestamp: String,
    /// The `[release] name` in effect: `KBUILD_BUILD_USER`, and
    /// `<name>-build` for `KBUILD_BUILD_HOST`.
    pub release_name: String,
    pub toolchains: Vec<(String, PathBuf)>,
    pub make_vars: BTreeMap<String, String>,
    pub targets: Vec<String>,
    pub fragments: Vec<Fragment>,
    pub remove_protected: bool,
    pub jobs: u32,
    pub keep_work: bool,
    pub ccache: Option<CcacheSetup>,
    pub out_dir: PathBuf,
    pub collect_image: bool,
    pub kmi_files: Vec<String>,
    pub expected_release: Option<String>,
    pub features: Option<FeatureJob>,
    /// Stop after the configuration step and copy `.config` to `<out_dir>/config`.
    pub until_configure: bool,
    /// Names the object count of this kind of build that the progress of
    /// the next one counts towards (`<profile>`, `baseline-<source>`).
    pub progress_key: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Phase {
    pub name: String,
    pub seconds: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Retry {
    pub reason: String,
    pub jobs_before: u32,
    pub jobs_after: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct CcacheRecord {
    pub dir: String,
    pub max_size: String,
    pub before: BTreeMap<String, i64>,
    pub after: BTreeMap<String, i64>,
    pub delta: BTreeMap<String, i64>,
    pub hits: i64,
    pub misses: i64,
    pub hit_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyRecord {
    pub sha256: String,
    pub generated: bool,
    pub restored: bool,
    pub unchanged_after_build: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleRecord {
    pub feature: String,
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub vermagic: Option<String>,
    pub signed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobOutput {
    pub phases: Vec<Phase>,
    pub jobs_used: u32,
    pub retries: Vec<Retry>,
    pub peak_rss_kb: Option<u64>,
    pub cgroup_peak_bytes: Option<u64>,
    pub ccache: Option<CcacheRecord>,
    pub image_sha256: String,
    pub image_bytes: u64,
    pub kernel_release: String,
    pub symvers: String,
    pub symvers_fallback: bool,
    pub deleted_files: Vec<String>,
    pub extra_files: Vec<String>,
    pub patches: Vec<PatchRecord>,
    pub integration: Option<IntegrationRecord>,
    pub modules: Vec<ModuleRecord>,
    pub assertions: Vec<Assertion>,
    pub signing_key: KeyRecord,
    pub warnings: Vec<String>,
    pub total_seconds: f64,
    /// Every blob the embed stage wrote; empty without module groups.
    pub embedded: Vec<EmbeddedRecord>,
    /// The round-2 record and log digest of each embed plugin that ran.
    pub embed_plugins: BTreeMap<String, EmbedPluginRecord>,
    /// The vendor module groups built by this build; `None` without them.
    pub module_groups: Option<Vec<modgroup::GroupRecord>>,
    /// The kernel types goldens that `lunar build --bless` wrote or removed.
    pub blessed: Vec<BlessedFile>,
}

pub fn parse_ccache_stats(text: &str) -> BTreeMap<String, i64> {
    let stats = text
        .split_once(CCACHE_MARKER)
        .map_or(text, |(_, rest)| rest);
    stats
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('\t')?;
            Some((key.trim().to_string(), value.trim().parse::<i64>().ok()?))
        })
        .collect()
}

pub fn ccache_record(
    setup: &CcacheSetup,
    before: BTreeMap<String, i64>,
    after: BTreeMap<String, i64>,
) -> CcacheRecord {
    let delta: BTreeMap<String, i64> = after
        .iter()
        .map(|(key, value)| (key.clone(), value - before.get(key).copied().unwrap_or(0)))
        .filter(|(_, value)| *value != 0)
        .collect();
    let get = |key: &str| delta.get(key).copied().unwrap_or(0);
    let hits = get("direct_cache_hit") + get("preprocessed_cache_hit");
    let misses = get("cache_miss");
    CcacheRecord {
        dir: setup.dir.display().to_string(),
        max_size: setup.max_size.clone(),
        before,
        after,
        delta,
        hits,
        misses,
        hit_rate: (hits + misses > 0).then(|| hits as f64 / (hits + misses) as f64),
    }
}

pub fn is_oom_log(tail: &str) -> bool {
    tail.lines().any(|line| {
        line.contains("Killed") || line.contains("Error 137") || line.contains("signal 9")
    })
}

pub fn halve_jobs(jobs: u32) -> u32 {
    (jobs / 2).max(1)
}

/// Make variable naming the AutoFDO profile (android16-6.12, android17-6.18).
pub const AUTOFDO_VAR: &str = "CLANG_AUTOFDO_PROFILE";
/// Content-addressed copies of AutoFDO profiles, below `LUNAR_HOME`.
pub const AUTOFDO_CACHE: &str = "cache/afdo";

/// The make variables to pass on the host runner, where the work tree lives
/// under `work/<build id>/`: a `$(srctree)/...` AutoFDO profile then has a
/// different path in every build, and ccache hashes the
/// `-fprofile-sample-use=` path as text (besides the profile's content), so
/// every object misses. Point the compiler at a copy named by the profile's
/// sha256 instead. `build.json` keeps the configured variables.
pub fn stable_autofdo_profile(
    home: &Home,
    src: &Path,
    vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut vars = vars.clone();
    let Some(rest) = vars
        .get(AUTOFDO_VAR)
        .and_then(|value| value.strip_prefix("$(srctree)/"))
    else {
        return Ok(vars);
    };
    let profile = src.join(rest);
    if !profile.is_file() {
        return Ok(vars);
    }
    let sha = content::sha256_file(&profile)?;
    let target = home.join(Path::new(AUTOFDO_CACHE).join(format!("{}.afdo", &sha[..16])))?;
    if !(target.is_file() && content::sha256_file(&target)? == sha) {
        home.create_dir_all(AUTOFDO_CACHE)?;
        let tmp = target.with_extension(format!("tmp-{}", std::process::id()));
        fs::copy(&profile, &tmp)
            .with_context(|| format!("cannot copy {} to {}", profile.display(), tmp.display()))?;
        fs::rename(&tmp, &target).with_context(|| format!("cannot rename {}", tmp.display()))?;
    }
    vars.insert(AUTOFDO_VAR.to_string(), target.display().to_string());
    Ok(vars)
}

pub fn common_make_args(
    view: &View,
    source: &Source,
    vars: &BTreeMap<String, String>,
    ccache: bool,
) -> Vec<String> {
    let mut args = vec![
        "make".to_string(),
        "-C".to_string(),
        view.src.display().to_string(),
        format!("O={}", view.out.display()),
        format!("ARCH={}", source.arch),
    ];
    for (key, value) in vars {
        args.push(format!("{key}={value}"));
    }
    if ccache {
        args.push("CC=ccache clang".to_string());
    }
    args
}

/// Marker of the musl-only kernel-build-tools layout (main-kernel-2026,
/// `linux_musl-x86`).
pub const MUSL_LIBC: &str = "lib64/libc_musl.so";

pub fn host_tool_flags(view: &View) -> Option<(String, String)> {
    let sysroot = view.toolchain("host-sysroot")?;
    let tools = view.toolchain("kernel-build-tools")?;
    // musl builds of libelf/libdw cannot be linked into glibc host programs
    // (gendwarfksyms crashes in libdw), so such branches use the host's own
    // libraries, like the container runner does.
    if tools.join(MUSL_LIBC).exists() {
        return None;
    }
    let triple = sysroot.join("lib/gcc/x86_64-linux");
    let mut versions: Vec<PathBuf> = fs::read_dir(&triple)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    let gcc = versions.pop()?;
    let libs = sysroot.join("x86_64-linux/lib64");
    let cflags = format!(
        "--sysroot={} -I{}",
        sysroot.join("sysroot").display(),
        tools.join("include").display()
    );
    let ldflags = format!(
        "--sysroot={} -B{gcc} -L{gcc} -L{libs} -L{lib64} -Wl,-rpath,{lib64} -fuse-ld=lld",
        sysroot.join("sysroot").display(),
        gcc = gcc.display(),
        libs = libs.display(),
        lib64 = tools.join("lib64").display()
    );
    Some((cflags, ldflags))
}

pub fn build_env(
    view: &View,
    release_name: &str,
    epoch: i64,
    timestamp: &str,
    ccache: Option<&CcacheSetup>,
    host: bool,
) -> Vec<(String, String)> {
    let maps = format!(
        "-ffile-prefix-map={}=. -ffile-prefix-map={}=.",
        view.src.display(),
        view.out.display()
    );
    let mut env = vec![
        ("KBUILD_BUILD_USER".to_string(), release_name.to_string()),
        (
            "KBUILD_BUILD_HOST".to_string(),
            format!("{release_name}-build"),
        ),
        ("KBUILD_BUILD_TIMESTAMP".to_string(), timestamp.to_string()),
        ("SOURCE_DATE_EPOCH".to_string(), epoch.to_string()),
        ("KCFLAGS".to_string(), maps.clone()),
        ("KAFLAGS".to_string(), maps.clone()),
        (
            "CC_COMPAT".to_string(),
            format!(
                "{}clang {maps}",
                if ccache.is_some() { "ccache " } else { "" }
            ),
        ),
    ];
    // bindgen loads libclang at run time. Without LIBCLANG_PATH it prefers a
    // versioned system libclang (e.g. /usr/lib/llvm-18) over the unversioned
    // libclang.so of the prebuilt clang, and older libclang rejects the
    // warning flags of newer kernels (6.18). Kleaf points it at the prebuilt
    // clang as well.
    if let Some(clang) = view.toolchain("clang") {
        env.push((
            "LIBCLANG_PATH".to_string(),
            clang.join("lib").display().to_string(),
        ));
    }
    if host {
        if let Some((cflags, ldflags)) = host_tool_flags(view) {
            env.push(("HOSTCFLAGS".to_string(), cflags));
            env.push(("HOSTLDFLAGS".to_string(), ldflags));
        }
        env.push((
            "CCACHE_IGNOREOPTIONS".to_string(),
            "-ffile-prefix-map=*".to_string(),
        ));
        env.push((
            "CCACHE_NAMESPACE".to_string(),
            HOST_CCACHE_NAMESPACE.to_string(),
        ));
    }
    if let (Some(setup), Some(dir)) = (ccache, &view.ccache) {
        let basedir = view
            .out
            .parent()
            .map_or_else(|| view.out.clone(), Path::to_path_buf);
        env.extend([
            ("CCACHE_DIR".to_string(), dir.display().to_string()),
            ("CCACHE_BASEDIR".to_string(), basedir.display().to_string()),
            ("CCACHE_NOHASHDIR".to_string(), "true".to_string()),
            ("CCACHE_COMPILERCHECK".to_string(), "content".to_string()),
            ("CCACHE_COMPRESS".to_string(), "true".to_string()),
            ("CCACHE_MAXSIZE".to_string(), setup.max_size.clone()),
        ]);
    }
    env
}

pub fn read_tail(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes {
        let _ = file.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn key_dir(home: &Home, name: &str) -> Result<PathBuf> {
    home.join(format!("{KEYS_DIR}/{name}"))
}

pub fn key_exists(home: &Home, name: &str) -> Result<bool> {
    Ok(key_dir(home, name)?.join(KEY_FILE).is_file())
}

fn restore_key(home: &Home, name: &str, out: &Path) -> Result<Option<String>> {
    let dir = key_dir(home, name)?;
    let pem = dir.join(KEY_FILE);
    if !pem.is_file() {
        return Ok(None);
    }
    let target = out.join(KEY_RELATIVE_OUT);
    fs::create_dir_all(&target).with_context(|| format!("cannot create {}", target.display()))?;
    let genkey = target.join(KEY_GENKEY);
    let copy = |from: &Path, to: &Path| {
        fs::copy(from, to)
            .map(|_| ())
            .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))
    };
    copy(&dir.join(KEY_GENKEY), &genkey)?;
    copy(&pem, &target.join(KEY_FILE))?;
    let cmd = dir.join(KEY_CMD);
    if cmd.is_file() {
        copy(&cmd, &target.join(KEY_CMD_NAME))?;
    }
    let newer = fs::metadata(target.join(KEY_FILE))?.modified()?;
    let older = newer
        .checked_sub(Duration::from_secs(60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    fs::OpenOptions::new()
        .write(true)
        .open(&genkey)
        .and_then(|file| file.set_modified(older))
        .with_context(|| format!("cannot set the time of {}", genkey.display()))?;
    Ok(Some(content::sha256_file(&pem)?))
}

fn harvest_key(home: &Home, name: &str, out: &Path) -> Result<String> {
    let built = out.join(KEY_RELATIVE_OUT);
    let pem = built.join(KEY_FILE);
    if !pem.is_file() {
        bail!(
            "the build did not produce {}; cannot store the module signing key",
            pem.display()
        );
    }
    let dir = key_dir(home, name)?;
    let staging = format!("{KEYS_DIR}/.{name}.{}.new", std::process::id());
    let stage = home.join(&staging)?;
    home.remove_tree(&staging)?;
    fs::create_dir_all(&stage).with_context(|| format!("cannot create {}", stage.display()))?;
    for (from, to) in [
        (KEY_FILE, KEY_FILE),
        (KEY_GENKEY, KEY_GENKEY),
        (KEY_CMD_NAME, KEY_CMD),
    ] {
        let from = built.join(from);
        if from.is_file() {
            fs::copy(&from, stage.join(to))
                .with_context(|| format!("cannot copy {}", from.display()))?;
        }
    }
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(stage.join(KEY_FILE), fs::Permissions::from_mode(0o600))?;
    if !stage.join(KEY_GENKEY).is_file() {
        let default = out.join(KEY_RELATIVE_OUT).join(KEY_GENKEY);
        bail!("the build did not produce {}", default.display());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    if dir.exists() {
        let _ = fs::remove_dir_all(&stage);
    } else {
        fs::rename(&stage, &dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    content::sha256_file(&dir.join(KEY_FILE))
}

fn delete_protected(src: &Path, files: &[String]) -> Result<Vec<String>> {
    let mut deleted = Vec::new();
    for file in files {
        let path = src.join(file);
        if path.symlink_metadata().is_ok() {
            fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))?;
            deleted.push(file.clone());
        }
    }
    Ok(deleted)
}

struct Phases(Vec<Phase>);

impl Phases {
    fn record(&mut self, name: &str, started: Instant) {
        self.add(name, started.elapsed().as_secs_f64());
    }

    fn add(&mut self, name: &str, seconds: f64) {
        self.0.push(Phase {
            name: name.to_string(),
            seconds,
        });
    }
}

struct Exec<'a> {
    env: &'a Env<'a>,
    mounts: &'a Mounts,
    vars: &'a [(String, String)],
    logs: PathBuf,
    rerun: &'a [String],
}

impl Exec<'_> {
    fn run(&self, name: &str, argv: Vec<String>, capture: bool) -> Result<RunOutcome> {
        self.run_in(name, argv, capture, None)
    }

    fn run_in(
        &self,
        name: &str,
        argv: Vec<String>,
        capture: bool,
        workdir: Option<PathBuf>,
    ) -> Result<RunOutcome> {
        let spec = RunSpec {
            argv,
            env: self.vars.to_vec(),
            workdir,
            log: Some(self.logs.join(format!("{name}.log"))),
            tee: !capture,
            capture,
            network: false,
        };
        self.env.runner.run(self.mounts, &spec)
    }

    fn run_ok(&self, name: &str, argv: Vec<String>) -> Result<RunOutcome> {
        let outcome = self.run(name, argv, false)?;
        self.require(name, &outcome)?;
        Ok(outcome)
    }

    fn require(&self, name: &str, outcome: &RunOutcome) -> Result<()> {
        if outcome.success() {
            return Ok(());
        }
        let log = self.logs.join(format!("{name}.log"));
        Err(exec::failure(name, outcome.exit_code, &log))
    }

    fn run_make(&self, name: &str, argv: Vec<String>) -> Result<()> {
        let outcome = self.run(name, argv, false)?;
        self.require_make(name, &outcome)
    }

    fn require_make(&self, name: &str, outcome: &RunOutcome) -> Result<()> {
        if outcome.success() {
            return Ok(());
        }
        let log = self.logs.join(format!("{name}.log"));
        Err(make_failure(name, outcome.exit_code, &log, self.rerun))
    }

    fn ccache_stats(&self, name: &str) -> Result<BTreeMap<String, i64>> {
        let script = format!("ccache -s; echo {CCACHE_MARKER}; ccache --print-stats");
        let outcome = self.run(name, vec!["sh".to_string(), "-c".to_string(), script], true)?;
        self.require(name, &outcome)?;
        Ok(parse_ccache_stats(&outcome.stdout))
    }
}

pub(super) fn make_failure(
    name: &str,
    exit_code: Option<i32>,
    log: &Path,
    rerun: &[String],
) -> anyhow::Error {
    exec::failure_with(name, exit_code, log, |excerpt| {
        let modpost = excerpt
            .first_error_line()
            .filter(|line| is_modpost_diagnostic(line))
            .or_else(|| {
                excerpt
                    .make_fallback_line()
                    .filter(|line| line.contains("Makefile.modpost"))
            });
        let mut details = match modpost {
            Some(line) => {
                let mut details = ErrorDetails::new("build.modpost_failed").hint(
                    "check that vmlinux or another module exports the symbol exactly once and add any missing namespace import",
                );
                if let Some(module) = modpost_module(line) {
                    details = details.next(explain_module(module));
                }
                details
            }
            None => ErrorDetails::new("build.make_failed").hint(
                "read the first error in the log, fix the source or configuration it names and build again",
            ),
        };
        details.next.extend_from_slice(rerun);
        Some(details)
    })
}

/// A modpost error: `ERROR: modpost: …`, `FATAL: modpost: …` (older
/// kernels) or `ERROR: "<symbol>" [<module>.ko] undefined!`.
fn is_modpost_diagnostic(line: &str) -> bool {
    line.contains("ERROR: modpost:")
        || line.contains("FATAL: modpost:")
        || line
            .split_once("ERROR: \"")
            .and_then(|(_, error)| error.split_once("\" ["))
            .is_some_and(|(_, error)| error.contains(".ko] undefined!"))
}

fn modpost_module(line: &str) -> Option<&str> {
    line.split('[').skip(1).find_map(|part| {
        let path = part.split_once(']')?.0;
        let module = path.rsplit('/').next()?.strip_suffix(".ko")?;
        (!module.is_empty()).then_some(module)
    })
}

fn explain_module(module: &str) -> String {
    if module.starts_with('-') {
        format!(
            "lunar explain --kind module -- {}",
            trust::shell_quote(module)
        )
    } else if module
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        format!("lunar explain {module} --kind module")
    } else {
        format!("lunar explain {} --kind module", trust::shell_quote(module))
    }
}

pub fn run(env: &Env, job: &Job) -> Result<JobOutput> {
    let started = Instant::now();
    let home = env.home;
    // The stages of `lunar build` belong to its profile build; a baseline
    // that it builds first runs within its Fetching stage.
    let stages = job.features.is_some();
    let mut phases = Phases(Vec::new());
    let mut warnings = Vec::new();
    let id = &job.id;
    let source = job.source;

    // The KMI values the vendors approve, read once from the staged view that
    // the features are built from, for the export and signature gates.
    let mut pins = Pins::default();
    if let Some(features) = &job.features {
        let names: Vec<&str> = features
            .planned
            .iter()
            .map(|feature| feature.spec.name.as_str())
            .collect();
        let today = crate::source::version::Date::today_utc();
        let scanned = staged_scan(features.scan.as_deref(), &features.view, &names)?;
        // The provider of the staged view's Rust runtime, as the scan job
        // read it from the vendor index; unknown without an index.
        let provider = match features.scan.as_deref() {
            Some(job) => crate::allow::ProviderScope::of_runtime(job.units.runtime.as_ref()),
            None => crate::allow::ProviderScope::Unknown,
        };
        for note in
            crate::kmi::scan::check_staged(&features.view, provider, &names, today, &scanned)?
        {
            progress::note(&note);
        }
        pins = Pins::read_staged(&features.view, provider, today)?;
    }

    if stages {
        progress::stage(Verb::Staging);
    }
    let stage = Instant::now();
    let worktree = progress::step(
        Verb::Staging,
        &format!("{} work tree at {}", source.id, job.tag),
        |_| fetch::create_worktree(home, source, &job.tag, id),
    )?;
    let src = if source.layout.kernel_dir == "." {
        worktree.clone()
    } else {
        worktree.join(&source.layout.kernel_dir)
    };
    let deleted_files = if job.remove_protected {
        delete_protected(&src, &source.layout.protected_exports)?
    } else {
        Vec::new()
    };
    phases.record("prepare", stage);

    let (patches, integration) = match &job.features {
        Some(features) => {
            let stage = Instant::now();
            let (patches, integration) = progress::step(
                Verb::Staging,
                &format!(
                    "{} patches and {} features",
                    features.patches.len(),
                    features.planned.len()
                ),
                |_| {
                    let patches =
                        feature::apply_patches(&home.tmp_dir()?, &src, &features.patches)?;
                    let integration = feature::integrate(
                        &src,
                        &features.view,
                        &features.planned,
                        &features.macros,
                        &features.menu,
                        &pins,
                        &features.generator(),
                    )?;
                    anyhow::Ok((patches, integration))
                },
            )?;
            phases.record("features", stage);
            (patches, Some(integration))
        }
        None => (Vec::new(), None),
    };
    // Round 1 of the embed stage: the embed plugins write the generated
    // files the first pass builds with (the module tables empty).
    let logs = job.out_dir.join("logs");
    fs::create_dir_all(&logs).with_context(|| format!("cannot create {}", logs.display()))?;
    let mut embed_round = match job.features.as_ref().and_then(|f| f.embed.as_deref()) {
        Some(embed) => {
            let stage = Instant::now();
            let planned = &job.features.as_ref().expect("features").planned;
            let mut round = EmbedRound::new(embed, planned, &src, &logs)?;
            embed_first(
                &mut || {
                    progress::step(Verb::Staging, "embed round 1", |_| round.first(embed, home))
                },
                &mut warnings,
            )?;
            phases.record("embed-1", stage);
            Some(round)
        }
        None => None,
    };

    let work = home.join(format!("work/{id}"))?;
    let has_modules = job
        .features
        .as_ref()
        .is_some_and(|f| !feature::module_features(&f.planned).is_empty());
    let mounts = Mounts {
        src,
        out: work.join("out"),
        toolchains: job.toolchains.clone(),
        ccache: job.ccache.as_ref().map(|c| c.dir.clone()),
        modules: has_modules.then(|| work.join(MODULES_WORK_DIR)),
        home: work.join("home"),
        tmp: work.join("tmp"),
    };
    for dir in [&mounts.out, &mounts.home, &mounts.tmp]
        .into_iter()
        .chain(mounts.modules.as_ref())
    {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    if let Some(ccache) = &job.ccache {
        fs::create_dir_all(&ccache.dir)
            .with_context(|| format!("cannot create {}", ccache.dir.display()))?;
    }
    let view = env.runner.view(&mounts)?;
    let vars = build_env(
        &view,
        &job.release_name,
        job.source_date_epoch,
        &job.timestamp,
        job.ccache.as_ref(),
        matches!(env.runner, Runner::Host(_)),
    );
    let exec = Exec {
        env,
        mounts: &mounts,
        vars: &vars,
        logs,
        rerun: &job.rerun,
    };
    let make_vars = if matches!(env.runner, Runner::Host(_)) {
        stable_autofdo_profile(home, &mounts.src, &job.make_vars)?
    } else {
        job.make_vars.clone()
    };
    let make = |extra: &[String]| -> Vec<String> {
        let mut argv = common_make_args(&view, source, &make_vars, job.ccache.is_some());
        argv.extend(extra.iter().cloned());
        argv
    };

    if stages {
        progress::stage(Verb::Compiling);
    }
    let stage = Instant::now();
    let restored = restore_key(home, &source.build.signing_key, &mounts.out)?;
    let requested = progress::step(Verb::Compiling, "configuration", |_| {
        configure(&exec, job, &mounts, &view, &make)
    })?;
    let final_config =
        fs::read_to_string(mounts.out.join(".config")).context("cannot read the final .config")?;
    let assertions = check_final_config(
        &requested,
        &final_config,
        &job.fragments,
        job.features
            .as_ref()
            .map_or(&[], |f| f.unsafe_keys.as_slice()),
    )?;
    if !matches!(source.toolchain.rust, RustSpec::None) {
        let defconfig =
            fs::read_to_string(mounts.src.join(&source.layout.defconfig)).unwrap_or_default();
        if kconfig::rust_dropped(&requested, &defconfig, &final_config) {
            bail!(
                "CONFIG_RUST=y of {} did not take effect: Kconfig turns Rust off when \
                 scripts/rust_is_available.sh finds rustc, bindgen or libclang unusable; \
                 run `make LLVM=1 rustavailable` in the kernel tree with this toolchain to see why",
                source.layout.defconfig
            );
        }
    }
    phases.record("configure", stage);

    if job.until_configure {
        copy_file(&mounts.out.join(".config"), &job.out_dir.join("config"))?;
        if !job.keep_work {
            fetch::remove_worktree(home, source, id)?;
        }
        return Ok(JobOutput {
            phases: phases.0,
            jobs_used: job.jobs,
            retries: Vec::new(),
            peak_rss_kb: None,
            cgroup_peak_bytes: None,
            ccache: None,
            image_sha256: String::new(),
            image_bytes: 0,
            kernel_release: String::new(),
            symvers: String::new(),
            symvers_fallback: false,
            deleted_files,
            extra_files: Vec::new(),
            patches,
            integration,
            modules: Vec::new(),
            assertions,
            signing_key: KeyRecord {
                sha256: String::new(),
                generated: false,
                restored: restored.is_some(),
                unchanged_after_build: true,
            },
            warnings,
            total_seconds: started.elapsed().as_secs_f64(),
            embedded: Vec::new(),
            embed_plugins: BTreeMap::new(),
            module_groups: None,
            blessed: Vec::new(),
        });
    }

    let before = match &job.ccache {
        Some(_) => Some(exec.ccache_stats("ccache-before")?),
        None => None,
    };

    // The kernel types of the features with [rust.bindgen], checked once their bindgen
    // ran; also after a failed make, where a type the golden lacks shows as a rustc error.
    let mut kernel_types = job.features.as_ref().and_then(|f| {
        KernelTypes::new(
            &f.planned,
            &job.source.kmi.branch,
            &f.view,
            f.bless.as_ref(),
            &f.bless_command,
            &mounts,
            &view,
            f.runtime(),
        )
    });
    let builtin_bindgen: Vec<(&feature::PlannedFeature, PathBuf)> =
        match (&kernel_types, &job.features) {
            (Some(gate), Some(features)) => features
                .planned
                .iter()
                .filter(|f| f.mode == FeatureMode::Builtin)
                .filter_map(|f| {
                    let dir = kernel_types::bindgen_dir_of(f)?;
                    Some((f, gate.builtin_cmd(&f.spec.name, dir)))
                })
                .collect(),
            _ => Vec::new(),
        };

    // With bless, the goldens of every batch that ran are written once,
    // at the end, whether the build passed or failed.
    let mut output = run_gated(&mut kernel_types, |kernel_types| -> Result<JobOutput> {
        let stage = Instant::now();
        let mut build = match build_image(&exec, job, &mounts, &view, &make, "build") {
            Ok(build) => build,
            Err(err) => {
                return Err(match kernel_types {
                    Some(gate) => gate.after_failure(&exec, &builtin_bindgen, err),
                    None => err,
                });
            }
        };
        phases.record("build", stage);

        let (symvers, symvers_fallback) = symvers_file(&mounts.out, || {
            progress::note(
                "make Image did not produce vmlinux.symvers; building the modules for Module.symvers",
            );
            let stage = Instant::now();
            let mut extra = vec![format!("-j{}", build.jobs_used)];
            if keep_going(job) {
                extra.push("-k".to_string());
            }
            extra.push("modules".to_string());
            let made = progress::step(Verb::Compiling, "modules for Module.symvers", |_| {
                exec.run_make("modules", make(&extra))
            });
            if let Err(err) = made {
                return Err(match kernel_types {
                    Some(gate) => gate.after_failure(&exec, &builtin_bindgen, err),
                    None => err,
                });
            }
            phases.record("modules", stage);
            Ok(())
        })?;

        if let Some(gate) = kernel_types {
            gate.check(&exec, &builtin_bindgen)?;
        }

        // Check feature member objects while debug information is present, for builtins as well
        // as modules. Core kernel objects and final vmlinux/ko files are deliberately excluded.
        if let Some(features) = &job.features {
            crate::build::capability::check_rust_runtime(&features.planned, &features.providers)?;
        }
        if let Some(features) = &job.features {
            let config = fs::read_to_string(mounts.out.join(".config"))
                .context("cannot read the final .config")?;
            let scan = features.scan.as_deref();
            let builtin: Vec<&feature::PlannedFeature> = features
                .planned
                .iter()
                .filter(|f| f.mode == FeatureMode::Builtin)
                .collect();
            // Every contributor in scope, of either mode: its objects are in
            // its host's unit. One outside the scope may not contribute to a
            // host in it, before any plugin reads the host's objects.
            if let Some(scan) = scan {
                inspect::contributors_in_scope(
                    features
                        .planned
                        .iter()
                        .filter_map(|f| f.spec.host().map(|host| (f.spec.name.as_str(), host))),
                    &scan.units,
                )?;
                for contributor in features.planned.iter().filter(|f| {
                    f.spec.host().is_some() && scan.units.inside.contains_key(&f.spec.name)
                }) {
                    scan.contributed(&contributor.spec.name);
                }
            }
            let none = crate::build::generate::Members::new();
            let units = builtin
                .iter()
                .filter(|f| f.spec.host().is_none())
                .map(|f| {
                    inspect_unit(
                        features,
                        &f.spec.name,
                        &mounts.out,
                        PathBuf::from(feature::LUNAR_DIR).join(feature::tree_dir(&f.spec.name)),
                        &f.spec.v2.facts,
                        integration
                            .as_ref()
                            .and_then(|record| record.members.get(&f.spec.name))
                            .unwrap_or(&none),
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            let inspection = inspect::run(
                &inspect::Inspector::of(scan),
                InspectMode::Builtin,
                &units,
                &mounts.out,
                true,
                features.runtime(),
                &mut dwarfdump(&exec, &mounts, &view),
            )?;
            for feature in builtin {
                progress::step(Verb::Checking, &feature.spec.name, |_| {
                    let name = &feature.spec.name;
                    let relative = PathBuf::from(feature::LUNAR_DIR).join(feature::tree_dir(name));
                    let dir = mounts.out.join(&relative);
                    let feature_pins = pins.feature(name);
                    let unit = inspection.unit(name);
                    let mut counts = InspectCounts::default();
                    if let Some(unit) = unit {
                        counts.signature_objects =
                            inspect::signature(unit, name, &feature_pins.aggregates)?;
                    }
                    let passed = crate::kmi::export_gate::check(
                        &dir,
                        &features.view.join(name),
                        &feature.spec.v2.facts,
                        &mounts.out.join(symvers),
                        name,
                        feature.mode,
                        Some(&job.source.id),
                        feature_pins,
                        &pin_scope(
                            &features.planned,
                            FeatureMode::Builtin,
                            name,
                            &features.view,
                        ),
                        inspection.export_facts(name)?,
                    )?;
                    gate_passed(name, passed);
                    check_kcfi_typeids(&dir, &feature.spec, &config, true)?;
                    if feature.spec.host().is_none() {
                        let v2 = &feature.spec.v2;
                        inspect::require_objects(
                            name,
                            inspection.objects(name),
                            &dir,
                            v2.build.object.iter().any(|o| o.get_ref().is_rust())
                                || !v2.build.subdir.is_empty(),
                        )?;
                    }
                    if let Some(unit) = unit {
                        counts.probes = inspect::hooks(unit, name, &dir)?;
                        counts.slots = inspect::slots(
                            unit,
                            name,
                            &feature.spec.v2.manifest.kmi.slots,
                            features.runtime(),
                        )?;
                        inspect::unjudged(unit, name)?;
                        if let Some(scan) = scan {
                            scan.inspected(name, counts);
                        }
                    }
                    anyhow::Ok(())
                })?;
            }
            let image = inspection.unit(IMAGE);
            let entries = legacy_list_gate(
                inspect::legacy(image)?,
                &mounts.out.join(symvers),
                &config,
                &features.planned,
                features.runtime(),
            )?;
            progress::detail(&format!(
                "{id}: legacy export list gate passed ({entries} entries)"
            ));
            if let (Some(scan), Some(_)) = (scan, image) {
                scan.inspected(
                    IMAGE,
                    InspectCounts {
                        legacy_entries: entries as u64,
                        ..InspectCounts::default()
                    },
                );
            }
        }

        let modules = if has_modules {
            let stage = Instant::now();
            let built = build_modules(
                &exec,
                job,
                &mounts,
                &view,
                &make,
                build.jobs_used,
                &pins,
                kernel_types,
                &mut warnings,
            )?;
            phases.record("module-build", stage);
            built
        } else {
            Vec::new()
        };

        let groups = match job.features.as_ref().and_then(|f| f.embed.as_deref()) {
            Some(embed) => embed_groups(
                &embed.groups,
                &embed.sets,
                &mut PipelineGroups {
                    env,
                    exec: &exec,
                    job,
                    embed,
                    round: embed_round.as_mut(),
                    home,
                    mounts: &mounts,
                    view: &view,
                    make: &make,
                    build: &mut build,
                    modules: &modules,
                    work: &work,
                },
                &mut phases,
                &mut warnings,
            )?,
            None => GroupsDone::default(),
        };

        let ccache = match (&job.ccache, before) {
            (Some(setup), Some(before)) => {
                let after = exec.ccache_stats("ccache-after")?;
                Some(ccache_record(setup, before, after))
            }
            _ => None,
        };

        let stage = Instant::now();
        let signing_key = finish_key(
            home,
            &source.build.signing_key,
            &mounts.out,
            restored,
            &mut warnings,
        )?;
        let kernel_release = fs::read_to_string(mounts.out.join("include/config/kernel.release"))
            .context("cannot read include/config/kernel.release")?
            .trim()
            .to_string();
        if let Some(expected) = &job.expected_release
            && &kernel_release != expected
        {
            bail!("kernel release is {kernel_release:?} but {expected:?} was expected");
        }
        let image = mounts.out.join(&source.build.image);
        if !image.is_file() {
            bail!("the build did not produce {}", image.display());
        }
        let image_sha256 = content::sha256_file(&image)?;
        let image_bytes = fs::metadata(&image)?.len();
        let extra_files = collect(job, &mounts, &image, symvers)?;
        phases.record("collect", stage);

        if !job.keep_work {
            fetch::remove_worktree(home, source, id)?;
        }

        Ok(JobOutput {
            phases: phases.0,
            jobs_used: build.jobs_used,
            retries: build.retries,
            peak_rss_kb: build.peak_rss_kb,
            cgroup_peak_bytes: build.cgroup_peak_bytes,
            ccache,
            image_sha256,
            image_bytes,
            kernel_release,
            symvers: symvers.to_string(),
            symvers_fallback,
            deleted_files,
            extra_files,
            patches,
            integration,
            modules,
            assertions,
            signing_key,
            warnings,
            total_seconds: started.elapsed().as_secs_f64(),
            embedded: groups.embedded,
            embed_plugins: groups.embed_plugins,
            module_groups: groups.module_groups,
            blessed: Vec::new(),
        })
    })?;
    if let Some(gate) = &mut kernel_types {
        output.blessed = std::mem::take(&mut gate.blessed);
    }
    Ok(output)
}

/// Runs `batches`, the batches of a build, with its kernel-types gate
/// `gate`, then finishes the gate ([`KernelTypes::finish`]): with bless,
/// the goldens that every batch derived are written once, whether the
/// batches passed or failed.
fn run_gated<'a, T>(
    gate: &mut Option<KernelTypes<'a>>,
    batches: impl FnOnce(&mut Option<KernelTypes<'a>>) -> Result<T>,
) -> Result<T> {
    let result = batches(gate);
    match gate {
        Some(gate) => gate.finish(result),
        None => result,
    }
}

fn configure(
    exec: &Exec,
    job: &Job,
    mounts: &Mounts,
    view: &View,
    make: &dyn Fn(&[String]) -> Vec<String>,
) -> Result<Vec<Requested>> {
    exec.run_make("configure-defconfig", make(&["gki_defconfig".to_string()]))?;
    if job.fragments.is_empty() {
        return Ok(Vec::new());
    }
    let fragments = mounts.out.join(FRAGMENT_DIR);
    fs::create_dir_all(&fragments)
        .with_context(|| format!("cannot create {}", fragments.display()))?;
    let mut merge = vec![
        "sh".to_string(),
        view.src.join(MERGE_CONFIG).display().to_string(),
        "-m".to_string(),
        "-O".to_string(),
        view.out.display().to_string(),
        view.out.join(".config").display().to_string(),
    ];
    let mut requested = Vec::new();
    for fragment in &job.fragments {
        let file = format!("{}.config", fragment.name);
        fs::write(fragments.join(&file), &fragment.text)
            .with_context(|| format!("cannot write fragment {file}"))?;
        merge.push(
            view.out
                .join(FRAGMENT_DIR)
                .join(&file)
                .display()
                .to_string(),
        );
        requested.extend(kconfig::parse_fragment(&fragment.text));
    }
    exec.run_make("configure-merge", merge)?;
    exec.run_make(
        "configure-olddefconfig",
        make(&["olddefconfig".to_string()]),
    )?;
    Ok(requested)
}

struct BuildOutcome {
    jobs_used: u32,
    retries: Vec<Retry>,
    peak_rss_kb: Option<u64>,
    cgroup_peak_bytes: Option<u64>,
}

impl BuildOutcome {
    /// Folds a later pass into this one: the lower job count, all retries,
    /// the higher peaks.
    fn merge(&mut self, later: BuildOutcome) {
        self.jobs_used = self.jobs_used.min(later.jobs_used);
        self.retries.extend(later.retries);
        self.peak_rss_kb = self.peak_rss_kb.max(later.peak_rss_kb);
        self.cgroup_peak_bytes = self.cgroup_peak_bytes.max(later.cgroup_peak_bytes);
    }
}

fn build_image(
    exec: &Exec,
    job: &Job,
    mounts: &Mounts,
    view: &View,
    make: &dyn Fn(&[String]) -> Vec<String>,
    log: &str,
) -> Result<BuildOutcome> {
    let rss_host = mounts.tmp.join(RSS_FILE);
    let rss_view = view.tmp.join(RSS_FILE);
    let cgroup = matches!(exec.env.runner, Runner::Container(_));
    let mut jobs = job.jobs.max(1);
    let mut retries = Vec::new();
    let mut peak_rss_kb: Option<u64> = None;
    let mut cgroup_peak: Option<u64> = None;
    loop {
        let _ = fs::remove_file(&rss_host);
        let mut extra = vec![format!("-j{jobs}")];
        if keep_going(job) {
            extra.push("-k".to_string());
        }
        extra.extend(job.targets.iter().cloned());
        let mut argv = vec![
            "python3".to_string(),
            "-c".to_string(),
            template::RSS_WRAPPER.to_string(),
            rss_view.display().to_string(),
            if cgroup { "1" } else { "0" }.to_string(),
        ];
        argv.extend(make(&extra));
        let counts = exec.env.home.join(format!("cache/progress/{log}"))?;
        let count_file = counts.join(&job.progress_key);
        let expected = fs::read_to_string(&count_file)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        let mut ran = None;
        let stepped = progress::step(
            Verb::Compiling,
            &format!("{} (make -j{jobs})", job.targets.join(" ")),
            |step| {
                step.count_objects(expected);
                let outcome = exec.run(log, argv, false)?;
                let ok = outcome.success();
                ran = Some((outcome, step.counted()));
                // A failed make fails the step; its error comes below,
                // after the out-of-memory retry.
                if ok {
                    Ok(())
                } else {
                    Err(anyhow!("make failed"))
                }
            },
        );
        let Some((outcome, counted)) = ran else {
            stepped?;
            bail!("make did not run");
        };
        if let Ok(text) = fs::read_to_string(&rss_host)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let rss = value["max_rss_kb"].as_u64();
            peak_rss_kb = peak_rss_kb.max(rss);
            cgroup_peak = cgroup_peak.max(value["cgroup_peak_bytes"].as_u64());
        }
        if outcome.success() {
            // Every build compiles a new tree, so the next one of this
            // profile compiles as many objects.
            if counted > 0 && fs::create_dir_all(&counts).is_ok() {
                let _ = fs::write(&count_file, format!("{counted}\n"));
            }
            return Ok(BuildOutcome {
                jobs_used: jobs,
                retries,
                peak_rss_kb,
                cgroup_peak_bytes: cgroup_peak,
            });
        }
        let log_file = exec.logs.join(format!("{log}.log"));
        let oom = is_oom_log(&read_tail(&log_file, 256 * 1024));
        if oom && jobs > MIN_JOBS_FOR_RETRY && retries.is_empty() {
            let next = halve_jobs(jobs);
            progress::warn(&format!(
                "make was killed (out of memory?) with -j{jobs}; retrying once with -j{next}"
            ));
            let kept = exec.logs.join(format!("{log}-oom.log"));
            let _ = fs::rename(&log_file, &kept);
            retries.push(Retry {
                reason: "make was killed (out of memory)".to_string(),
                jobs_before: jobs,
                jobs_after: next,
            });
            jobs = next;
            continue;
        }
        return Err(make_failure(log, outcome.exit_code, &log_file, exec.rerun));
    }
}

fn finish_key(
    home: &Home,
    name: &str,
    out: &Path,
    restored: Option<String>,
    warnings: &mut Vec<String>,
) -> Result<KeyRecord> {
    let produced = content::sha256_file(&out.join(KEY_RELATIVE_OUT).join(KEY_FILE))?;
    match restored {
        Some(stored) => {
            let unchanged = stored == produced;
            if !unchanged {
                warnings.push(
                    "the build regenerated certs/signing_key.pem instead of using the stored key; the Image is not reproducible"
                        .to_string(),
                );
            }
            Ok(KeyRecord {
                sha256: stored,
                generated: false,
                restored: true,
                unchanged_after_build: unchanged,
            })
        }
        None => Ok(KeyRecord {
            sha256: harvest_key(home, name, out)?,
            generated: true,
            restored: false,
            unchanged_after_build: true,
        }),
    }
}

pub fn module_kcflags(vars: &[(String, String)], module_dir: &Path) -> String {
    let base = vars
        .iter()
        .find(|(key, _)| key == "KCFLAGS")
        .map_or("", |(_, value)| value.as_str());
    let map = format!("-ffile-prefix-map={}=.", module_dir.display());
    if base.is_empty() {
        map
    } else {
        format!("{base} {map}")
    }
}

pub fn module_make_args(
    module: &ModuleSource,
    view_dir: &Path,
    kcflags: &str,
    extra_symbols: &[PathBuf],
    jobs: u32,
) -> Vec<String> {
    let mut args = vec![format!("M={}", view_dir.display())];
    args.extend(module.config.iter().cloned());
    args.push(format!("KCFLAGS={kcflags}"));
    if !extra_symbols.is_empty()
        || !module.stock_symvers.is_empty()
        || !module.external_imports.is_empty()
    {
        args.push(format!(
            "KBUILD_EXTRA_SYMBOLS={}",
            extra_symbols
                .iter()
                .map(|path| path.display().to_string())
                .chain(
                    module
                        .stock_symvers
                        .iter()
                        .chain(&module.external_imports)
                        .map(|path| view_dir.join(path).display().to_string()),
                )
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    args.push(format!("-j{jobs}"));
    args.push("modules".to_string());
    args
}

fn find_modules(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("cannot read {}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            find_modules(&path, found)?;
        } else if path.extension().is_some_and(|ext| ext == "ko") {
            found.push(path);
        }
    }
    Ok(())
}

/// The built unit of the planned feature `id` whose objects the build
/// wrote to `relative` below `base`, with its source facts `facts` and the
/// members that generate added to it `members`: its build description
/// when it is in the runtime's scope.
fn inspect_unit(
    features: &FeatureJob,
    id: &str,
    base: &Path,
    relative: PathBuf,
    facts: &FeatureFacts,
    members: &crate::build::generate::Members,
) -> Result<inspect::Unit> {
    let scan = features.scan.as_deref();
    let inside = scan.is_some_and(|scan| scan.units.inside.contains_key(id));
    Ok(inspect::Unit {
        id: id.to_string(),
        base: base.to_path_buf(),
        relative,
        vendor: scan
            .and_then(|scan| scan.units.outside.get(id))
            .cloned()
            .unwrap_or_default(),
        inside: if inside {
            Some(inspect::build_of(&features.view.join(id), facts, members)?)
        } else {
            None
        },
        provider: features.runtime().is_some_and(|r| r.is_provider(id)),
    })
}

/// The pinned toolchain's `llvm-dwarfdump --debug-info` of the copy of an
/// object for the inspect stage, never of the object the build wrote. The
/// host runner reads the copy where it is; a container sees only its
/// mounts, so the copy is copied again into a directory of its own below
/// the build's `tmp`, and removed after.
fn dwarfdump<'a>(
    exec: &'a Exec<'a>,
    mounts: &'a Mounts,
    view: &'a View,
) -> impl FnMut(&Path, &str) -> Result<String> + 'a {
    move |copy: &Path, tag: &str| {
        // Use the pinned toolchain's path in the runner view, for both host and container
        // execution. An independently installed dwarfdump must never take its place.
        let tool = view
            .toolchain("clang")
            .context("C/Rust signature checks require the pinned clang toolchain")?
            .join("bin/llvm-dwarfdump");
        // Removed when dropped, whatever happens from here on.
        let private = match exec.env.runner.kind() {
            RunnerKind::Host => None,
            RunnerKind::Container => {
                let (dir, relative) = dwarf_copy(&mounts.tmp, copy, tag)?;
                Some((dir, view.tmp.join(relative)))
            }
        };
        let path = private.as_ref().map_or(copy, |(_, seen)| seen.as_path());
        let result = exec.run(
            tag,
            vec![
                tool.display().to_string(),
                "--debug-info".to_string(),
                path.display().to_string(),
            ],
            true,
        );
        drop(private);
        let result = result?;
        exec.require(tag, &result)?;
        Ok(result.stdout)
    }
}

/// A directory that is removed with everything in it when dropped.
struct RemovedOnDrop(PathBuf);

impl Drop for RemovedOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copies the private copy `copy` of an object into a new directory below
/// `tmp` (the build's, which a container sees) for the llvm-dwarfdump run
/// `tag`: the directory gets a name no other run has and is created, never
/// taken over, and it goes when the result is dropped, also when the copy
/// fails. Returns it and the copy's path relative to `tmp`.
fn dwarf_copy(tmp: &Path, copy: &Path, tag: &str) -> Result<(RemovedOnDrop, PathBuf)> {
    static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = copy.file_name().context("an object copy without a name")?;
    let mut attempt = 0;
    let (dir, name) = loop {
        let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("lunar-inspect-{tag}-{}-{run}", std::process::id());
        let dir = tmp.join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => break (RemovedOnDrop(dir), name),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("cannot create {}", dir.display()));
            }
        }
    };
    fs::File::open(copy)
        .and_then(|mut from| {
            let mut to = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.0.join(file))?;
            std::io::copy(&mut from, &mut to)
        })
        .with_context(|| format!("cannot copy {} for llvm-dwarfdump", copy.display()))?;
    Ok((dir, Path::new(&name).join(file)))
}

/// The progress lines of the CRC pin gate and the native export gate of `feature`.
fn gate_passed(feature: &str, passed: crate::kmi::export_gate::Passed) {
    progress::detail(&format!(
        "{feature}: crc pin gate passed ({} objects)",
        passed.pin_objects
    ));
    progress::detail(&format!(
        "{feature}: native export gate passed ({} exports)",
        passed.exports
    ));
}

/// What the CRC pin gate of `feature`, planned in `mode`, needs of the other planned
/// features: the staged directories of the features planned in the same mode that lie
/// below its own (a contributor has no directory of its own, so it is never one), the
/// features planned in the same mode that contribute sources to it, with their vendor
/// directories in `staged`, and, for a module, the objects that Kbuild links from
/// their parts and the host's.
fn pin_scope(
    planned: &[feature::PlannedFeature],
    mode: FeatureMode,
    feature: &str,
    staged: &crate::build::staged::StagedView,
) -> crate::kmi::export_gate::PinScope {
    let below = format!("{}/", feature::tree_dir(feature));
    let contributors: Vec<&feature::PlannedFeature> = planned
        .iter()
        .filter(|f| f.mode == mode && f.spec.host() == Some(feature))
        .collect();
    let mut linked: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    if mode == FeatureMode::Module {
        for f in &contributors {
            for entry in f.spec.v2.build.contribute.iter().map(|e| e.get_ref()) {
                if entry.host == feature {
                    linked
                        .entry(PathBuf::from(format!("{}.o", entry.object)))
                        .or_default()
                        .insert(f.spec.name.clone());
                }
            }
        }
    }
    crate::kmi::export_gate::PinScope {
        nested: planned
            .iter()
            .filter(|f| f.mode == mode && f.spec.host().is_none())
            .filter_map(|f| feature::tree_dir(&f.spec.name).strip_prefix(&below))
            .map(PathBuf::from)
            .collect(),
        contributors: contributors
            .iter()
            .map(|f| (f.spec.name.clone(), staged.join(&f.spec.name)))
            .collect(),
        linked,
    }
}

/// The symbol versions in the build output `out` that the export checks
/// and the legacy list gate read, and whether they are the fallback:
/// `vmlinux.symvers`, else the kernel's `Module.symvers`, which
/// `make_modules` (the modules build) writes. An error with neither.
fn symvers_file(
    out: &Path,
    make_modules: impl FnOnce() -> Result<()>,
) -> Result<(&'static str, bool)> {
    if out.join(VMLINUX_SYMVERS).is_file() {
        return Ok((VMLINUX_SYMVERS, false));
    }
    make_modules()?;
    if !out.join(MODULE_SYMVERS).is_file() {
        bail!("neither {VMLINUX_SYMVERS} nor {MODULE_SYMVERS} exists in the output directory");
    }
    Ok((MODULE_SYMVERS, true))
}

/// The legacy export list gate of the image's list `found` (as the
/// runtime's plugin read it; `None` without one or without the plugin),
/// with its symbol versions `symvers` and final `.config` `config`: the
/// list against the declarations of `planned`, on every build, and the
/// lookup that the Rust runtime `runtime` names, when there is one.
/// Returns the number of entries.
fn legacy_list_gate(
    found: Option<Vec<kmi::legacy_symbol_gate::Entry>>,
    symvers: &Path,
    config: &str,
    planned: &[feature::PlannedFeature],
    runtime: Option<&crate::build::rust_runtime::Runtime>,
) -> Result<usize> {
    kmi::legacy_symbol_gate::check_list(
        found,
        symvers,
        config,
        &legacy_declarations(planned, config),
        runtime,
    )
}

/// The `[abi] legacy_symbol_get` declarations of the built-in features
/// that the final `.config` enables. The module form of a feature that
/// declares entries is skipped: its objects cannot add to the list (the
/// listing macro fails to compile with `MODULE` and the lookup reads only
/// vmlinux), so its declarations describe only its built-in form.
fn legacy_declarations(
    planned: &[feature::PlannedFeature],
    config: &str,
) -> Vec<kmi::legacy_symbol_gate::Declaration> {
    let mut declared = Vec::new();
    for feature in planned {
        let v2 = &feature.spec.v2;
        let entries = &v2.manifest.abi.legacy_symbol_get;
        if entries.is_empty() || feature.mode != FeatureMode::Builtin {
            continue;
        }
        let enabled = v2.options.get("enable").is_none_or(|enable| {
            let line = format!("CONFIG_{}=y", enable.symbol);
            config.lines().any(|l| l.trim() == line)
        });
        if enabled {
            declared.push(kmi::legacy_symbol_gate::Declaration {
                feature: feature.spec.name.clone(),
                entries: entries.clone(),
            });
        }
    }
    declared
}

/// Whether `.config` sets `CONFIG_<symbol>` to y or m.
fn config_enables(symbol: &str, config: &str) -> bool {
    let prefix = format!("CONFIG_{symbol}=");
    config
        .lines()
        .filter_map(|line| line.trim().strip_prefix(prefix.as_str()))
        .any(|value| value == "y" || value == "m")
}

/// The kCFI type words of a feature's `[abi] kcfi_typeid` functions.
/// A built-in feature's enable option may be off in the kernel `.config`;
/// a module that was built has its objects.
fn check_kcfi_typeids(
    dir: &Path,
    spec: &feature::FeatureSpec,
    config: &str,
    builtin: bool,
) -> Result<()> {
    let v2 = &spec.v2;
    let typeids = &v2.manifest.abi.kcfi_typeid;
    if typeids.is_empty() {
        return Ok(());
    }
    // A feature that is in the profile but configured off has no objects.
    if let Some(enable) = v2.options.get("enable")
        && builtin
        && !config_enables(&enable.symbol, config)
    {
        progress::detail(&format!(
            "{}: kCFI type word gate skipped: CONFIG_{} is off",
            spec.name, enable.symbol
        ));
        return Ok(());
    }
    match kmi::legacy_symbol_gate::check_kcfi(dir, &spec.name, typeids, config)? {
        kmi::legacy_symbol_gate::KcfiOutcome::Checked(n) => progress::detail(&format!(
            "{}: kCFI type word gate passed ({n} functions)",
            spec.name
        )),
        kmi::legacy_symbol_gate::KcfiOutcome::NoKcfi => progress::detail(&format!(
            "{}: kCFI type word gate skipped: the kernel is built without kCFI",
            spec.name
        )),
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "the module build needs the job, its mounts and views, make, the pins and the warnings of the build"
)]
fn build_modules(
    exec: &Exec,
    job: &Job,
    mounts: &Mounts,
    view: &View,
    make: &dyn Fn(&[String]) -> Vec<String>,
    jobs: u32,
    pins: &Pins,
    kernel_types: &mut Option<KernelTypes>,
    warnings: &mut Vec<String>,
) -> Result<Vec<ModuleRecord>> {
    let features = job
        .features
        .as_ref()
        .ok_or_else(|| anyhow!("modules requested without features"))?;
    crate::build::capability::check_rust_runtime(&features.planned, &features.providers)?;
    let (Some(mod_host), Some(mod_view)) = (&mounts.modules, &view.modules) else {
        bail!("the module directory is not mounted");
    };
    let mut staged = feature::stage_modules(
        mod_host,
        &features.view,
        &features.planned,
        &features.macros,
        pins,
        &features.generator(),
    )?;

    let symvers = mounts.out.join(MODULE_SYMVERS);
    if !symvers.is_file() {
        progress::detail(&format!("creating {MODULE_SYMVERS} from vmlinux.symvers"));
        let from = mounts.out.join("vmlinux.symvers");
        fs::copy(&from, &symvers).with_context(|| {
            format!(
                "{} is missing and cannot be created from {}",
                symvers.display(),
                from.display()
            )
        })?;
    }
    progress::step(Verb::Compiling, "modules_prepare", |_| {
        exec.run_make(
            "modules-prepare",
            make(&[format!("-j{jobs}"), "modules_prepare".to_string()]),
        )
    })?;
    for required in [MODPOST, SIGN_FILE, SIGNING_PEM, SIGNING_X509] {
        if !mounts.out.join(required).is_file() {
            bail!(
                "{} is missing after modules_prepare; cannot build and sign modules",
                mounts.out.join(required).display()
            );
        }
    }

    // Sign with the kernel's own CONFIG_MODULE_SIG_HASH, as the module swap does: android16-6.12
    // GKI uses sha1, and the BoringSSL sign-file from build-tools signs nothing else.
    let config =
        fs::read_to_string(mounts.out.join(".config")).context("cannot read the final .config")?;
    let hash = embed::sig_hash(&config)?;
    let sign_file = view.out.join(SIGN_FILE).display().to_string();
    let pem = view.out.join(SIGNING_PEM).display().to_string();
    let x509 = view.out.join(SIGNING_X509).display().to_string();
    let modules_dist = job.out_dir.join(modcheck::MODULES_DIR);
    fs::create_dir_all(&modules_dist)
        .with_context(|| format!("cannot create {}", modules_dist.display()))?;
    let mut records: Vec<ModuleRecord> = Vec::new();
    let mut extra_symbols: Vec<PathBuf> = Vec::new();
    // The exports so far, for the symbols of the modules with stock
    // providers: the kernel's, then each module's as it is built.
    let mut known = kmi::parse_symvers(
        &fs::read_to_string(&symvers)
            .with_context(|| format!("cannot read {}", symvers.display()))?,
    );
    let mut built_names: BTreeSet<String> = BTreeSet::new();
    let keep = ["-k".to_string()];
    let mut failed: Option<anyhow::Error> = None;
    for module in &mut staged {
        let providers = stock_symbols::providers_of(&features.planned, &module.name);
        let mut stock_exports: BTreeMap<String, kmi::Export> = BTreeMap::new();
        let mut stock_imports: Vec<String> = Vec::new();
        let mut complete = true;
        for provider in &providers {
            let not_passed = match stock_symbols::resolve(
                provider,
                &built_names,
                features.stock.as_ref(),
                &job.source.kmi.branch,
            )? {
                stock_symbols::Source::Built => None,
                stock_symbols::Source::Stock(text) => {
                    let relative =
                        PathBuf::from(STOCK_SYMVERS_DIR).join(format!("{provider}.symvers"));
                    let path = module.dir.join(&relative);
                    fs::create_dir_all(module.dir.join(STOCK_SYMVERS_DIR))
                        .with_context(|| format!("cannot create {}", path.display()))?;
                    fs::write(&path, &text)
                        .with_context(|| format!("cannot write {}", path.display()))?;
                    progress::detail(&format!(
                        "{}: symbol versions of stock provider {provider} from module set {}",
                        module.name,
                        features.stock.as_ref().map_or("?", |s| s.name.as_str())
                    ));
                    stock_exports.extend(kmi::parse_symvers(&text));
                    stock_imports.push(text);
                    module.stock_symvers.push(relative);
                    None
                }
                stock_symbols::Source::Unchecked(why) => {
                    Some(stock_symbols::unchecked(&module.name, provider, &why))
                }
                stock_symbols::Source::Missing(why) => {
                    Some(stock_symbols::missing(&module.name, provider, &why))
                }
            };
            if let Some(problem) = not_passed {
                complete = false;
                let warning = problem.to_string();
                levels::report(&warning);
                warnings.push(warning);
            }
        }
        let module = &*module;
        let view_dir = mod_view.join(feature::tree_dir(&module.name));
        let kcflags = module_kcflags(exec.vars, &view_dir);
        let mut argv = make(if keep_going(job) { &keep } else { &[] });
        argv.extend(module_make_args(
            module,
            &view_dir,
            &kcflags,
            &extra_symbols,
            jobs,
        ));
        let made = progress::step(Verb::Compiling, &format!("module {}", module.name), |_| {
            exec.run_make(
                &format!("module-{}", feature::flat_name(&module.name)),
                argv,
            )
        });
        let planned = features.planned.iter().find(|f| f.spec.name == module.name);
        let bindgen: Vec<(&feature::PlannedFeature, PathBuf)> = planned
            .filter(|_| kernel_types.is_some())
            .and_then(|f| {
                Some((
                    f,
                    KernelTypes::module_cmd(&module.dir, kernel_types::bindgen_dir_of(f)?),
                ))
            })
            .into_iter()
            .collect();
        if let Err(err) = made {
            let Some(gate) = kernel_types else {
                return Err(err);
            };
            let err = gate.after_failure(exec, &bindgen, err);
            if !keep_going(job) {
                return Err(err);
            }
            // With bless the other modules still run their bindgen, so that one build
            // writes the goldens of all of them.
            failed.get_or_insert(err);
            continue;
        }
        if let Some(gate) = kernel_types {
            gate.check(exec, &bindgen)?;
        }
        let module_pins = pins.feature(&module.name);
        // Staged module directories always exist; their successful build must leave
        // objects to inspect, including C-only modules (which have no probe records).
        let facts = module_facts(planned, &module.name)?;
        let scan = features.scan.as_deref();
        if let Some(scan) = scan {
            inspect::contributors_in_scope(
                features
                    .planned
                    .iter()
                    .filter_map(|f| f.spec.host().map(|host| (f.spec.name.as_str(), host)))
                    .filter(|(_, host)| *host == module.name),
                &scan.units,
            )?;
        }
        let inspection = inspect::run(
            &inspect::Inspector::of(scan),
            InspectMode::Module,
            &[inspect_unit(
                features,
                &module.name,
                mod_host,
                PathBuf::from(feature::tree_dir(&module.name)),
                &facts,
                &module.members,
            )?],
            &mounts.out,
            false,
            features.runtime(),
            &mut dwarfdump(exec, mounts, view),
        )?;
        let unit = inspection.unit(&module.name);
        let mut counts = InspectCounts::default();
        if let Some(unit) = unit {
            counts.signature_objects =
                inspect::signature(unit, &module.name, &module_pins.aggregates)?;
        }
        let passed = crate::kmi::export_gate::check(
            &module.dir,
            &features.view.join(&module.name),
            &facts,
            &module.dir.join("Module.symvers"),
            &module.name,
            FeatureMode::Module,
            Some(&job.source.id),
            module_pins,
            &pin_scope(
                &features.planned,
                FeatureMode::Module,
                &module.name,
                &features.view,
            ),
            inspection.export_facts(&module.name)?,
        )?;
        gate_passed(&module.name, passed);
        let spec = planned.map(|f| &f.spec);
        if let Some(spec) = spec {
            check_kcfi_typeids(&module.dir, spec, &config, false)?;
        }
        inspect::require_objects(
            &module.name,
            inspection.objects(&module.name),
            &module.dir,
            true,
        )?;
        if let Some(unit) = unit {
            counts.probes = inspect::hooks(unit, &module.name, &module.dir)?;
            // A module that is not a planned feature declares no slots.
            let declared = spec.map_or(&[][..], |spec| spec.v2.manifest.kmi.slots.as_slice());
            counts.slots = inspect::slots(unit, &module.name, declared, features.runtime())?;
            inspect::unjudged(unit, &module.name)?;
            if let Some(scan) = scan {
                scan.inspected(&module.name, counts);
            }
        }
        extra_symbols.push(view_dir.join(MODULE_SYMVERS));

        let mut found = Vec::new();
        find_modules(&module.dir, &mut found)?;
        if found.is_empty() {
            bail!(
                "building module {} produced no .ko file (is CONFIG_*=m wired in its Makefile?)",
                module.name
            );
        }
        let mut external_imports = module
            .external_imports
            .iter()
            .map(|path| fs::read_to_string(module.dir.join(path)))
            .collect::<std::io::Result<Vec<_>>>()?;
        // The KMI check resolves the stock providers' symbols with them.
        external_imports.extend(stock_imports);
        let external_imports = external_imports.join("\n");
        let mut parsed: Vec<(String, modcheck::ModuleInfo)> = Vec::new();
        for host_ko in found {
            let relative = host_ko
                .strip_prefix(&module.dir)
                .context("module path outside its directory")?
                .to_path_buf();
            let file_name = host_ko
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .context("module without a file name")?;
            let view_ko = view_dir.join(&relative).display().to_string();
            let tag = format!("{}-{file_name}", feature::flat_name(&module.name));
            exec.run_ok(
                &format!("module-strip-{tag}"),
                vec![
                    "llvm-strip".to_string(),
                    "--strip-debug".to_string(),
                    view_ko.clone(),
                ],
            )?;
            exec.run_ok(
                &format!("module-sign-{tag}"),
                vec![
                    sign_file.clone(),
                    hash.clone(),
                    pem.clone(),
                    x509.clone(),
                    view_ko,
                ],
            )?;
            let data =
                fs::read(&host_ko).with_context(|| format!("cannot read {}", host_ko.display()))?;
            if !modcheck::has_signature(&data) {
                bail!("{} has no signature after signing", host_ko.display());
            }
            let info = modcheck::parse_module(&data)
                .with_context(|| format!("cannot parse {}", host_ko.display()))?;
            if records.iter().any(|r| r.name == file_name) {
                bail!("two modules are named {file_name}");
            }
            parsed.push((file_name.clone(), info.clone()));
            let target = modules_dist.join(&file_name);
            write_module_dist(&target, &data, &external_imports)?;
            records.push(ModuleRecord {
                feature: module.name.clone(),
                name: file_name.clone(),
                path: format!("{}/{file_name}", modcheck::MODULES_DIR),
                sha256: content::sha256_file(&target)?,
                size: data.len() as u64,
                vermagic: info.modinfo_value("vermagic").map(str::to_string),
                signed: true,
            });
        }
        for (file, info) in &parsed {
            known.extend(stock_symbols::module_exports(
                &crate::device::modules::module_name(file),
                info,
            ));
        }
        if !providers.is_empty() {
            let exports = stock_symbols::module_check_exports(
                &module.dir,
                &module.external_imports,
                &known,
                &stock_exports,
            )?;
            for (file, info) in &parsed {
                for problem in
                    stock_symbols::check_module(&module.name, file, info, &exports, complete)
                {
                    let warning = problem.to_string();
                    levels::report(&warning);
                    warnings.push(warning);
                }
            }
        }
        built_names.extend(
            parsed
                .iter()
                .map(|(file, _)| crate::device::modules::module_name(file)),
        );
    }
    match failed {
        Some(err) => Err(err),
        None => Ok(records),
    }
}

/// Whether make keeps going after an error: with `lunar build --bless`, so that the
/// bindgen of every feature runs and one build writes all the goldens it can derive.
fn keep_going(job: &Job) -> bool {
    job.features.as_ref().is_some_and(|f| f.bless.is_some())
}

fn write_module_dist(target: &Path, data: &[u8], external_imports: &str) -> Result<()> {
    fs::write(target, data).with_context(|| format!("cannot write {}", target.display()))?;
    if !external_imports.is_empty() {
        let table = modcheck::external_imports_path(target);
        fs::write(&table, external_imports)
            .with_context(|| format!("cannot write {}", table.display()))?;
    }
    Ok(())
}

/// The embed stage of a build between its rounds: the targets, read
/// right after staging, and what round 1 wrote.
struct EmbedRound {
    targets: Vec<crate::plugin::embed::EmbedTarget>,
    owned: crate::plugin::embed::Owned,
    /// The staged kernel source the plugins write into.
    src: PathBuf,
    /// The build's log directory, which gets each round's plugin log.
    logs: PathBuf,
}

impl EmbedRound {
    /// The embed stage of a build right after staging: every target's
    /// staged inventory.
    fn new(
        embed: &EmbedJob,
        planned: &[feature::PlannedFeature],
        src: &Path,
        logs: &Path,
    ) -> Result<EmbedRound> {
        let mut targets = Vec::new();
        for id in &embed.targets {
            let feature = planned
                .iter()
                .find(|f| &f.spec.name == id)
                .ok_or_else(|| anyhow!("embed target {id} is not a planned feature"))?;
            let inventory = crate::plugin::embed::staged_inventory(src, id)?;
            let plugin = embed
                .index
                .plugin_of(id)
                .ok_or_else(|| anyhow!("embed target {id} names no plugin"))?;
            targets.push(crate::plugin::embed::EmbedTarget::of(
                id,
                embed.index.vendor_of(id),
                plugin,
                feature.mode,
                &feature.spec.v2.build,
                inventory,
            )?);
        }
        Ok(EmbedRound {
            targets,
            owned: crate::plugin::embed::Owned::default(),
            src: src.to_path_buf(),
            logs: logs.to_path_buf(),
        })
    }

    /// Round 1: the embed plugins write the generated files for the first
    /// pass.
    fn first(
        &mut self,
        embed: &EmbedJob,
        home: &Home,
    ) -> Result<Vec<crate::plugin::embed::EmbedOutput>> {
        let consumer = crate::plugin::embed::Consumer {
            groups: embed.hook_groups(None),
            modules: Vec::new(),
            facts: None,
        };
        self.run(embed, 1, &consumer, home)
    }

    /// Round 2: the consumer's plugin gets the groups, the signed modules
    /// and the facts; lunar writes the files and the blobs it asks for.
    fn second(
        &mut self,
        embed: &EmbedJob,
        built: &[modgroup::BuiltGroup],
        signed: &[crate::plugin::embed::SignedModule],
        facts: Vec<u8>,
        home: &Home,
    ) -> Result<Vec<crate::plugin::embed::EmbedOutput>> {
        let consumer = crate::plugin::embed::Consumer {
            groups: embed.hook_groups(Some(built)),
            modules: signed.to_vec(),
            facts: Some(facts),
        };
        self.run(embed, 2, &consumer, home)
    }

    fn run(
        &mut self,
        embed: &EmbedJob,
        round: u32,
        consumer: &crate::plugin::embed::Consumer,
        home: &Home,
    ) -> Result<Vec<crate::plugin::embed::EmbedOutput>> {
        let env = crate::plugin::hook::HookEnv {
            home,
            index: &embed.index,
            registry: &embed.hooks.registry,
            lunar_exe: &embed.hooks.lunar_exe,
            bwrap: embed.hooks.bwrap.clone(),
        };
        crate::plugin::embed::run_round(
            &env,
            &embed.hooks.plugins,
            &crate::plugin::embed::EmbedInput {
                round,
                build: embed.build.clone(),
                keys: &embed.keys,
                targets: &self.targets,
                consumer,
                src: &self.src,
                logs: &self.logs,
            },
            &mut self.owned,
        )
    }
}

/// What the module groups leave in build.json.
#[derive(Default)]
struct GroupsDone {
    module_groups: Option<Vec<modgroup::GroupRecord>>,
    embedded: Vec<EmbeddedRecord>,
    embed_plugins: BTreeMap<String, EmbedPluginRecord>,
}

/// The steps of the module groups after the first Image pass, which
/// [`embed_groups`] runs in its order: the build runs them for real
/// ([`PipelineGroups`]), a test runs fakes that record each call.
trait GroupSteps {
    /// Builds the groups against the first module set: the msm trees and
    /// the DDK builds of the members.
    fn build(
        &mut self,
        jobs: &[modgroup::GroupJob],
        first: &LoadedSet,
    ) -> Result<(Vec<modgroup::BuiltGroup>, Vec<modgroup::GroupRecord>)>;
    /// Signs and compresses the members ([`embed::sign`]).
    fn sign(&mut self, products: &[embed::Product]) -> Result<Vec<SignedModule>>;
    /// Round 2 of the embed stage, and build.json's `embedded` of what
    /// its plugins asked for.
    fn embed(
        &mut self,
        built: &[modgroup::BuiltGroup],
        signed: &[SignedModule],
    ) -> Result<(Vec<EmbedOutput>, Vec<EmbeddedRecord>)>;
    /// The sha256 of the certificate the members were signed with.
    fn certificate(&mut self) -> Result<String>;
    /// The second Image pass.
    fn pass2(&mut self, embedded: usize) -> Result<()>;
    /// The final raw Image.
    fn image(&mut self) -> Result<Vec<u8>>;
}

/// Round 1 of the embed stage (`round` runs it): the warnings of its
/// plugins go to the build's.
fn embed_first(
    round: &mut dyn FnMut() -> Result<Vec<EmbedOutput>>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let outputs = round()?;
    report_embed_warnings(&outputs, warnings);
    Ok(())
}

fn report_embed_warnings(outputs: &[EmbedOutput], warnings: &mut Vec<String>) {
    for line in outputs.iter().flat_map(EmbedOutput::warning_lines) {
        levels::report(&line);
        warnings.push(line);
    }
}

/// The module groups of a build after its first Image pass, only when it
/// has lunar-built groups: build them against the first module set, sign
/// what the DDK wrote (no hook runs between), run round 2 of the embed
/// stage, build the Image again with the same key and require every blob
/// in it. Without groups nothing runs: no round 2 and no second pass.
fn embed_groups(
    groups: &[(modgroup::GroupJob, String)],
    sets: &[LoadedSet],
    steps: &mut dyn GroupSteps,
    phases: &mut Phases,
    warnings: &mut Vec<String>,
) -> Result<GroupsDone> {
    if groups.is_empty() {
        return Ok(GroupsDone::default());
    }
    let stage = Instant::now();
    let jobs: Vec<modgroup::GroupJob> = groups.iter().map(|(g, _)| g.clone()).collect();
    let first = sets
        .first()
        .ok_or_else(|| anyhow!("the module groups need an allowlisted module set"))?;
    let (built, records) = steps.build(&jobs, first)?;
    phases.record("module-groups", stage);

    let stage = Instant::now();
    let signed = steps.sign(&sign_order(&built))?;
    phases.record("sign", stage);

    let stage = Instant::now();
    let (outputs, embedded) = steps.embed(&built, &signed)?;
    report_embed_warnings(&outputs, warnings);
    let embed_plugins = outputs
        .into_iter()
        .map(|output| {
            (
                output.plugin,
                EmbedPluginRecord {
                    record: output.record,
                    log: output.log.map(|log| log.sha256),
                },
            )
        })
        .collect();
    phases.record("embed", stage);

    let stage = Instant::now();
    let key_before = steps.certificate()?;
    steps.pass2(signed.len())?;
    if steps.certificate()? != key_before {
        bail!(
            "{SIGNING_X509} changed during the second Image pass; the embedded modules are signed with the old key"
        );
    }
    let image = steps.image()?;
    // Every blob lunar signed, as it wrote it: round 2 requires each one
    // to be asked for, so this does not rest on the record step.
    let blobs: Vec<(&str, &[u8])> = signed
        .iter()
        .map(|m| (m.name.as_str(), m.zst.as_slice()))
        .collect();
    embed::check_image(&image, &blobs)?;
    phases.record("build-pass2", stage);
    Ok(GroupsDone {
        module_groups: Some(records),
        embedded,
        embed_plugins,
    })
}

/// The members of the built groups in the order lunar strips, signs and
/// compresses them: the groups by their group.toml `id`, the members of
/// each by normalized name. The DDK builds them in dependency order.
fn sign_order(built: &[modgroup::BuiltGroup]) -> Vec<embed::Product> {
    let mut groups: Vec<&modgroup::BuiltGroup> = built.iter().collect();
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    groups
        .into_iter()
        .flat_map(|group| {
            let mut members: Vec<&(String, Vec<u8>)> = group.members.iter().collect();
            members.sort_by_cached_key(|(name, _)| (modules::module_name(name), name.clone()));
            members.into_iter().map(|(name, raw)| embed::Product {
                group: group.dir.clone(),
                name: name.clone(),
                raw: raw.clone(),
            })
        })
        .collect()
}

/// The steps of [`embed_groups`] in a build.
struct PipelineGroups<'a> {
    env: &'a Env<'a>,
    exec: &'a Exec<'a>,
    job: &'a Job<'a>,
    embed: &'a EmbedJob,
    /// Round 1, which ran before the first pass.
    round: Option<&'a mut EmbedRound>,
    home: &'a Home,
    mounts: &'a Mounts,
    view: &'a View,
    make: &'a dyn Fn(&[String]) -> Vec<String>,
    build: &'a mut BuildOutcome,
    modules: &'a [ModuleRecord],
    work: &'a Path,
}

impl GroupSteps for PipelineGroups<'_> {
    fn build(
        &mut self,
        jobs: &[modgroup::GroupJob],
        first: &LoadedSet,
    ) -> Result<(Vec<modgroup::BuiltGroup>, Vec<modgroup::GroupRecord>)> {
        // Resolution gave the groups a consumer, so round 1 ran; a build
        // with groups never goes on without its second round.
        if self.round.is_none() {
            bail!("the module groups have no embed round 1 to continue");
        }
        let ctx = modgroup::ddk::Ctx {
            env: self.env,
            job: self.job,
            logs: self.exec.logs.clone(),
            jobs: self.build.jobs_used,
            home_dir: self.mounts.home.clone(),
            tmp_dir: self.mounts.tmp.clone(),
        };
        modgroup::build_groups(
            &ctx,
            jobs,
            first,
            &self.work.join(MODGROUP_WORK_DIR),
            &self.job.out_dir,
        )
    }

    /// `make modules_prepare` first when sign-file or the key is missing.
    fn sign(&mut self, products: &[embed::Product]) -> Result<Vec<SignedModule>> {
        let (exec, mounts, view) = (self.exec, self.mounts, self.view);
        let signing = [SIGN_FILE, SIGNING_PEM, SIGNING_X509];
        if signing.iter().any(|f| !mounts.out.join(f).is_file()) {
            progress::step(Verb::Compiling, "sign-file and the signing key", |_| {
                exec.run_make(
                    "embed-prepare",
                    (self.make)(&[
                        format!("-j{}", self.build.jobs_used),
                        "modules_prepare".to_string(),
                    ]),
                )
            })?;
        }
        for required in signing {
            if !mounts.out.join(required).is_file() {
                bail!(
                    "{} is missing after modules_prepare; cannot sign the module groups",
                    mounts.out.join(required).display()
                );
            }
        }
        let config = fs::read_to_string(mounts.out.join(".config"))
            .context("cannot read the final .config")?;
        let sign_file = view.out.join(SIGN_FILE).display().to_string();
        let pem = view.out.join(SIGNING_PEM).display().to_string();
        let x509 = view.out.join(SIGNING_X509).display().to_string();
        let mut run = |name: &str, argv: Vec<String>| exec.run_ok(name, argv).map(|_| ());
        progress::step(Verb::Compiling, "signing the module groups", |_| {
            embed::sign(
                products,
                &mut embed::Signing {
                    host_dir: &mounts.out.join(embed::WORK_DIR),
                    view_dir: &view.out.join(embed::WORK_DIR),
                    sign_file: &sign_file,
                    pem: &pem,
                    x509: &x509,
                    config: &config,
                    arch: &self.job.source.arch,
                    run: &mut run,
                },
            )
        })
    }

    fn embed(
        &mut self,
        built: &[modgroup::BuiltGroup],
        signed: &[SignedModule],
    ) -> Result<(Vec<EmbedOutput>, Vec<EmbeddedRecord>)> {
        let (Some(features), Some(round)) = (&self.job.features, self.round.as_deref_mut()) else {
            bail!("the module groups have no embed round 1 to continue");
        };
        let facts = group_facts(
            self.home,
            self.job,
            self.embed,
            features,
            self.mounts,
            self.modules,
            built,
        )?;
        let outputs = progress::step(Verb::Staging, "embed round 2", |_| {
            round.second(self.embed, built, signed, facts, self.home)
        })?;
        let embedded = embed_records(self.embed, &outputs, signed, built)?;
        Ok((outputs, embedded))
    }

    fn certificate(&mut self) -> Result<String> {
        content::sha256_file(&self.mounts.out.join(SIGNING_X509))
    }

    fn pass2(&mut self, embedded: usize) -> Result<()> {
        progress::note(&format!(
            "building the Image again with {embedded} embedded modules"
        ));
        let second = build_image(
            self.exec,
            self.job,
            self.mounts,
            self.view,
            self.make,
            "build-pass2",
        )?;
        self.build.merge(second);
        Ok(())
    }

    fn image(&mut self) -> Result<Vec<u8>> {
        let image = self.mounts.out.join(&self.job.source.build.image);
        fs::read(&image).with_context(|| format!("cannot read {}", image.display()))
    }
}

/// The facts of round 2 ([`embed::facts`]): the first pass's exports and
/// builtin modules, the modules of module features, the modules the build
/// expects not to load, the built groups and the module sets.
fn group_facts(
    home: &Home,
    job: &Job,
    embed: &EmbedJob,
    features: &FeatureJob,
    mounts: &Mounts,
    modules: &[ModuleRecord],
    built: &[modgroup::BuiltGroup],
) -> Result<Vec<u8>> {
    let vmlinux: BTreeMap<String, String> = kmi::parse_symvers(
        &fs::read_to_string(mounts.out.join("vmlinux.symvers"))
            .context("cannot read this kernel's vmlinux.symvers")?,
    )
    .into_iter()
    .filter(|(_, e)| e.module == "vmlinux")
    .map(|(s, e)| (s, e.crc))
    .collect();
    let builtin = match fs::read_to_string(mounts.out.join("modules.builtin")) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).context("cannot read modules.builtin"),
    };
    let built_modules = modules
        .iter()
        .map(|m| {
            let path = job.out_dir.join(&m.path);
            let data =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let info = modcheck::parse_module(&data)
                .with_context(|| format!("cannot parse {}", path.display()))?;
            Ok((m.name.clone(), info))
        })
        .collect::<Result<Vec<_>>>()?;
    let groups: Vec<embed::GroupFacts> = built
        .iter()
        .map(|group| embed::GroupFacts {
            id: &group.dir,
            name: &group.name,
            members: &group.members,
            computed: &group.computed,
            msm: &group.msm,
        })
        .collect();
    let dirs = embed
        .build
        .sets
        .iter()
        .map(|name| crate::device::moduleset::module_set_dir(home, name))
        .collect::<Result<Vec<_>>>()?;
    if embed.sets.len() != dirs.len() {
        bail!(
            "{} module sets were read for the facts, but the build has {}",
            embed.sets.len(),
            dirs.len()
        );
    }
    let sets: Vec<embed::SetFacts> = embed
        .build
        .sets
        .iter()
        .zip(&dirs)
        .zip(&embed.sets)
        .map(|((name, dir), loaded)| embed::SetFacts { name, dir, loaded })
        .collect();
    embed::facts(&embed::FactsInput {
        vmlinux: &vmlinux,
        builtin: &builtin,
        built: &built_modules,
        not_loaded: &features.not_loaded.names,
        groups: &groups,
        sets: &sets,
    })
}

/// build.json's `embedded`: one entry per blob a plugin asked for.
fn embed_records(
    embed: &EmbedJob,
    outputs: &[crate::plugin::embed::EmbedOutput],
    signed: &[crate::plugin::embed::SignedModule],
    built: &[modgroup::BuiltGroup],
) -> Result<Vec<EmbeddedRecord>> {
    let mut records = Vec::new();
    for output in outputs {
        if output.blobs.is_empty() {
            continue;
        }
        let (revision, origin) = embed.revision(&output.plugin)?;
        for (feature, module) in &output.blobs {
            let signed = signed
                .iter()
                .find(|m| &m.name == module)
                .ok_or_else(|| anyhow!("module {module} was asked for but not signed"))?;
            let group = built
                .iter()
                .find(|g| g.dir == signed.group)
                .ok_or_else(|| anyhow!("module {module} belongs to no built group"))?;
            records.push(EmbeddedRecord {
                feature: feature.clone(),
                module: module.clone(),
                group: embed::EmbeddedGroup {
                    id: group.dir.clone(),
                    name: group.name.clone(),
                },
                raw_sha256: signed.raw_sha256.clone(),
                sha256: signed.sha256.clone(),
                size: signed.size,
                zst_sha256: content::hex(&<sha2::Sha256 as sha2::Digest>::digest(&signed.zst)),
                zst_size: signed.zst.len() as u64,
                plugin: output.plugin.clone(),
                from: output.from.clone(),
                revision: revision.clone(),
                origin: origin.to_string(),
            });
        }
    }
    Ok(records)
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::copy(from, to)
        .map(|_| ())
        .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))
}

fn collect(job: &Job, mounts: &Mounts, image: &Path, symvers: &str) -> Result<Vec<String>> {
    let dist = &job.out_dir;
    fs::create_dir_all(dist).with_context(|| format!("cannot create {}", dist.display()))?;
    copy_file(&mounts.out.join(symvers), &dist.join(symvers))?;
    copy_file(&mounts.out.join(".config"), &dist.join(".config"))?;
    if job.collect_image {
        copy_file(image, &dist.join("Image"))?;
        copy_file(&mounts.out.join("System.map"), &dist.join("System.map"))?;
        copy_file(
            &mounts.out.join("include/config/kernel.release"),
            &dist.join("kernel.release"),
        )?;
    }
    let mut extra = Vec::new();
    if job.collect_image {
        for name in OPTIONAL_DIST_FILES {
            let from = mounts.out.join(name);
            if from.is_file() {
                copy_file(&from, &dist.join(name))?;
                extra.push((*name).to_string());
            }
        }
    }
    let tree = dist.join(kmi::TREE_DIR);
    for file in &job.kmi_files {
        let from = mounts.src.join(file);
        if from.is_dir() {
            copy_tree(&from, &tree.join(file))?;
        } else if from.is_file() {
            copy_file(&from, &tree.join(file))?;
        }
    }
    Ok(extra)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from).with_context(|| format!("cannot read {}", from.display()))? {
        let path = entry?.path();
        let target = to.join(path.file_name().unwrap_or_default());
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else if path.is_file() {
            copy_file(&path, &target)?;
        }
    }
    Ok(())
}

pub fn prune_worktrees(home: &Home, bare_repos: &[PathBuf]) -> Result<()> {
    let tmp = home.tmp_dir()?;
    for bare in bare_repos {
        if bare.join("HEAD").is_file() {
            crate::infra::git::run(
                &tmp,
                &["--git-dir", &bare.to_string_lossy(), "worktree", "prune"],
            )?;
        }
    }
    Ok(())
}

/// The scan of the staged vendor view `staged` for the planned
/// features `names`. A plan with features has a scan job, set up before
/// the build: without one the Rust sources would go unchecked, so that is
/// an error, never an empty scan.
/// The source facts of the staged module `name`: those of its planned
/// feature `planned`. Every staged module is a planned feature, so a
/// module without one is a bug of lunar, never a module without facts.
fn module_facts(
    planned: Option<&feature::PlannedFeature>,
    name: &str,
) -> Result<Arc<FeatureFacts>> {
    match planned {
        Some(feature) => Ok(feature.spec.v2.facts.clone()),
        None => bail!("lunar bug: the staged module {name} is no planned feature"),
    }
}

fn staged_scan(
    scan: Option<&kmi::scan::ScanJob>,
    staged: &crate::build::staged::StagedView,
    names: &[&str],
) -> Result<kmi::scan::Scanned> {
    match scan {
        Some(job) => job.scan(staged),
        None if !names.is_empty() => bail!(
            "the build plans the features {} but set up no scan of their sources, so lunar cannot check them",
            names.join(", ")
        ),
        None => kmi::scan::Scanned::new(
            staged.main(),
            lunar_plugin_api::scan::ScanView::Staged,
            kmi::scan::Units::default(),
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn planned_features_without_a_scan_job_are_an_error() {
        let dir = crate::build::staged::StagedView::single(std::env::temp_dir(), Vec::new());
        let err = staged_scan(None, &dir, &["core/a"]).err().expect("refused");
        assert!(
            format!("{err:#}").contains("plans the features core/a but set up no scan"),
            "{err:#}"
        );
        let empty = staged_scan(None, &dir, &[]).unwrap();
        assert!(empty.output().is_none());
    }
    use crate::infra::error::{assert_error_golden, error_report};
    use crate::infra::runner::{View, container_view};

    // Guard: the copy a container's llvm-dwarfdump reads is in a directory
    // created for the run alone, never one that was there before, and the
    // directory goes on every path, a failed copy included.
    #[test]
    fn a_dwarf_copy_has_a_new_directory_that_always_goes() {
        let dir = scratch_dir("dwarf-copy");
        let tmp = dir.join("tmp");
        fs::create_dir(&tmp).unwrap();
        let copy = dir.join("bridge.o");
        fs::write(&copy, b"private bytes").unwrap();
        // What another writer of the build's tmp put at the old name.
        let planted = tmp.join("lunar-inspect-signature-demo-0");
        fs::create_dir(&planted).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", planted.join("bridge.o")).unwrap();
        let (private, relative) = dwarf_copy(&tmp, &copy, "signature-demo-0").unwrap();
        assert_ne!(private.0, planted);
        assert_eq!(fs::read(tmp.join(&relative)).unwrap(), b"private bytes");
        assert!(
            !fs::symlink_metadata(tmp.join(&relative))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let seen = private.0.clone();
        drop(private);
        assert!(!seen.exists());
        assert!(fs::symlink_metadata(planted.join("bridge.o")).is_ok());
        // A copy that fails leaves no directory behind.
        let err = dwarf_copy(&tmp, &dir.join("gone.o"), "signature-demo-1")
            .err()
            .expect("no copy");
        assert!(format!("{err:#}").contains("for llvm-dwarfdump"), "{err:#}");
        let left: Vec<_> = fs::read_dir(&tmp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [planted.file_name().unwrap().to_owned()]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/pipeline")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Runs the configure step of a build whose `make` prints `diagnostic`
    /// and exits 2; its error and the step's log.
    fn fake_make_failure(dir: &Path, diagnostic: &str) -> (anyhow::Error, PathBuf) {
        use crate::infra::runner::HostRunner;
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let make = bin.join("make");
        fs::write(&make, "#!/bin/sh\nprintf '%s\\n' \"$1\" >&2\nexit 2\n").unwrap();
        fs::set_permissions(&make, fs::Permissions::from_mode(0o755)).unwrap();
        let home = Home::new(dir.join("home"));
        let runner = Runner::Host(HostRunner {
            home: home.clone(),
            search_dirs: vec![bin],
        });
        let mounts = Mounts {
            src: dir.join("src"),
            out: dir.join("out"),
            toolchains: Vec::new(),
            ccache: None,
            modules: None,
            home: dir.join("build-home"),
            tmp: dir.join("tmp"),
        };
        for path in [&mounts.src, &mounts.out, &mounts.home, &mounts.tmp] {
            fs::create_dir_all(path).unwrap();
        }
        let source: Source = toml::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../templates/project/sources/android14-6.1.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        let job = Job {
            id: "demo".to_string(),
            rerun: vec!["lunar build demo".to_string()],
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
            out_dir: dir.to_path_buf(),
            collect_image: false,
            kmi_files: Vec::new(),
            expected_release: None,
            features: None,
            until_configure: true,
            progress_key: "demo".to_string(),
        };
        let env = Env {
            home: &home,
            runner: &runner,
        };
        let view = runner.view(&mounts).unwrap();
        let logs = dir.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let exec = Exec {
            env: &env,
            mounts: &mounts,
            vars: &[],
            logs: logs.clone(),
            rerun: &job.rerun,
        };
        let make = |_: &[String]| vec!["make".to_string(), diagnostic.to_string()];
        let err = configure(&exec, &job, &mounts, &view, &make).unwrap_err();
        (err, logs.join("configure-defconfig.log"))
    }

    #[test]
    fn make_failure_codes_the_first_compiler_error() {
        let dir = scratch_dir("make-error");
        let (err, log) = fake_make_failure(
            &dir,
            "  CC      drivers/x/bar.o\ndrivers/x/bar.c:4:5: error: invalid type\nmake: *** [scripts/Makefile.modpost:145: Module.symvers] Error 1",
        );
        assert_error_golden(
            &err,
            "build.make_failed",
            &format!("{}:2", log.display()),
            &[(&dir, "<work>")],
        );
    }

    #[test]
    fn make_failure_codes_modpost_and_explains_its_module() {
        let dir = scratch_dir("modpost-error");
        let (err, log) = fake_make_failure(
            &dir,
            "  MODPOST Module.symvers\nERROR: modpost: \"foo\" [drivers/x/bar.ko] undefined!",
        );
        assert_error_golden(
            &err,
            "build.modpost_failed",
            &format!("{}:2", log.display()),
            &[(&dir, "<work>")],
        );
        assert_eq!(
            error_report(&err).next,
            ["lunar explain bar --kind module", "lunar build demo"]
        );

        for (line, next) in [
            (
                "ERROR: \"foo\" [drivers/x/bar.ko] undefined!",
                vec!["lunar explain bar --kind module", "lunar build demo"],
            ),
            (
                "make[2]: *** [scripts/Makefile.modpost:145: Module.symvers] Error 1",
                vec!["lunar build demo"],
            ),
            // Older kernels stop modpost with FATAL:, then make reports
            // the recipe: `at` is the FATAL line.
            (
                "FATAL: modpost: Section mismatches detected.\nmake[2]: *** [scripts/Makefile.modpost:59: vmlinux.symvers] Error 1",
                vec!["lunar build demo"],
            ),
        ] {
            let (err, log) = fake_make_failure(&dir, line);
            let report = error_report(&err);
            assert_eq!(report.code, "build.modpost_failed");
            assert_eq!(report.at, Some(format!("{}:1", log.display())));
            assert_eq!(report.next, next);
        }

        // A source line that a compiler warning quotes is not modpost's
        // FATAL: line.
        let (err, log) = fake_make_failure(
            &dir,
            "drivers/x/a.c:3:5: warning: unused result\n    3 |     pr_err(\"FATAL: timeout\");\nERROR: modpost: \"foo\" [drivers/x/bar.ko] undefined!",
        );
        let report = error_report(&err);
        assert_eq!(report.code, "build.modpost_failed");
        assert_eq!(report.at, Some(format!("{}:3", log.display())));
    }

    #[test]
    fn the_final_config_sets_forced_loading_only_with_its_unsafe_key() {
        use crate::plugin::keys::{Effect, UnsafeKey};
        let requested = [Requested {
            symbol: "CONFIG_MODULES".to_string(),
            value: Some("y".to_string()),
        }];
        let key = UnsafeKey {
            key: "force_module_load".to_string(),
            suffix: "-forceload".to_string(),
            effects: vec![
                Effect::ModuleVersionsIgnored,
                Effect::ModuleSignaturesInvalid,
            ],
            banner: Vec::new(),
            selects: vec!["vendor:lunar/core/force_module_load".to_string()],
            plugin: "force-module-load".to_string(),
            from: "vendor lunar".to_string(),
            commit: None,
            doc: None,
        };
        let set = "CONFIG_MODULES=y\nCONFIG_MODULE_FORCE_LOAD=y\n";
        let unset = "CONFIG_MODULES=y\n# CONFIG_MODULE_FORCE_LOAD is not set\n";
        // A feature or fragment that turns forced loading on without the key.
        let err = check_final_config(&requested, set, &[], &[]).unwrap_err();
        assert!(err.to_string().starts_with("E-UNSAFE-CONFIG"), "{err:#}");
        let err =
            check_final_config(&requested, unset, &[], std::slice::from_ref(&key)).unwrap_err();
        assert!(err.to_string().contains("force_module_load"), "{err:#}");
        check_final_config(&requested, set, &[], std::slice::from_ref(&key)).unwrap();
        check_final_config(&requested, unset, &[], &[]).unwrap();
        // A requested value that did not take effect is reported first.
        let err =
            check_final_config(&requested, "# CONFIG_MODULES is not set\n", &[], &[]).unwrap_err();
        assert!(err.to_string().contains("did not take effect"), "{err:#}");
    }

    #[test]
    fn a_failed_assertion_names_where_the_value_comes_from() {
        let fragment = |name: &str, text: &str, origins: &[(&str, &str)]| Fragment {
            name: name.to_string(),
            text: text.to_string(),
            origins: origins
                .iter()
                .map(|(s, o)| (s.to_string(), o.to_string()))
                .collect(),
        };
        let fragments = [
            fragment(
                "lunar-features",
                "CONFIG_A=y\nCONFIG_B=y\n",
                &[("CONFIG_A", "feature f"), ("CONFIG_B", "feature f")],
            ),
            fragment(
                "profile-inline",
                "CONFIG_B=m\nCONFIG_C=y\n",
                &[("CONFIG_B", "boards/device/d/device.toml:7")],
            ),
        ];
        let failed: Vec<Assertion> = ["CONFIG_A", "CONFIG_B", "CONFIG_C", "CONFIG_D"]
            .iter()
            .map(|s| Assertion {
                symbol: s.to_string(),
                expected: "y".to_string(),
                actual: "is not set".to_string(),
                ok: false,
            })
            .collect();
        let failed: Vec<&Assertion> = failed.iter().collect();
        assert_eq!(
            failed_assertions(&failed, &fragments),
            [
                "  CONFIG_A: requested y, found is not set (from feature f)",
                "  CONFIG_B: requested y, found is not set (from boards/device/d/device.toml:7)",
                "  CONFIG_C: requested y, found is not set (from fragment profile-inline)",
                "  CONFIG_D: requested y, found is not set",
            ]
        );
    }

    #[test]
    fn config_enables_reads_y_and_m_only() {
        let config = "CONFIG_A=y\nCONFIG_AB=m\n# CONFIG_C is not set\nCONFIG_D=n\n";
        assert!(config_enables("A", config));
        assert!(config_enables("AB", config));
        assert!(!config_enables("C", config));
        assert!(!config_enables("D", config));
        assert!(!config_enables("B", config));
    }

    /// The feature `tests/legacy`, built in or as a module, whose built-in
    /// form declares one legacy entry, in the scratch directory `name`.
    fn legacy_feature(name: &str) -> (PathBuf, feature::FeatureSpec) {
        let dir = scratch_dir(name);
        fs::write(
            dir.join("manifest.toml"),
            r#"
name = "Legacy fixture"
authors = ["test"]
license = { spdx = "GPL-2.0" }
[origin]
kind = "original"
[support]
modes = ["builtin", "module"]
branches = ["*"]
[abi]
legacy_symbol_get = ["provider:provider_register"]
"#,
        )
        .unwrap();
        fs::write(
            dir.join("config.toml"),
            r#"
[enable]
title = "Legacy"
"#,
        )
        .unwrap();
        fs::write(
            dir.join("build.toml"),
            r#"
[[object]]
name = "legacy"
sources = ["legacy.c"]
when = "enable"
"#,
        )
        .unwrap();
        fs::write(
            dir.join("README.md"),
            "# Legacy fixture\n\nLists one legacy export when built in.\n",
        )
        .unwrap();
        let spec = feature::load_v2(
            &dir,
            "tests/legacy",
            false,
            crate::build::manifest::Vendors::OnDisk { runtime: None },
            &Default::default(),
        )
        .unwrap();
        (dir, spec)
    }

    #[test]
    fn legacy_declarations_skip_the_module_form_and_a_module_takes_its_facts() {
        let (_, spec) = legacy_feature("legacy-declarations");
        let planned = |mode| feature::PlannedFeature {
            spec: spec.clone(),
            mode,
            layer_config: false,
        };
        // The facts of a staged module are those of its planned feature;
        // a module that is none is a bug, not a module without facts.
        let module = planned(FeatureMode::Module);
        let facts = module_facts(Some(&module), "tests/legacy").unwrap();
        assert!(Arc::ptr_eq(&facts, &module.spec.v2.facts));
        let err = module_facts(None, "tests/other").unwrap_err();
        assert_eq!(
            err.to_string(),
            "lunar bug: the staged module tests/other is no planned feature"
        );
        let declared = legacy_declarations(
            &[planned(FeatureMode::Builtin)],
            "CONFIG_LUNAR_TESTS_LEGACY=y\n",
        );
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].feature, "tests/legacy");
        assert_eq!(declared[0].entries, ["provider:provider_register"]);
        assert!(legacy_declarations(&[planned(FeatureMode::Builtin)], "").is_empty());
        // The module form adds nothing, whatever the config says about its enable.
        for config in [
            "CONFIG_LUNAR_TESTS_LEGACY=m\n",
            "CONFIG_LUNAR_TESTS_LEGACY=y\n",
        ] {
            assert!(legacy_declarations(&[planned(FeatureMode::Module)], config).is_empty());
        }
    }

    #[test]
    fn without_a_rust_runtime_the_legacy_list_is_still_compared() {
        let (dir, spec) = legacy_feature("legacy-no-runtime");
        let planned = |mode| feature::PlannedFeature {
            spec: spec.clone(),
            mode,
            layer_config: false,
        };
        // Without a Rust runtime the list is still compared: an image
        // with no legacy list fails
        // a build whose built-in feature declares an entry, and passes one
        // that declares none.
        let symvers = dir.join("vmlinux.symvers");
        fs::write(&symvers, "").unwrap();
        let err = legacy_list_gate(
            None,
            &symvers,
            "CONFIG_LUNAR_TESTS_LEGACY=y\n",
            &[planned(FeatureMode::Builtin)],
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "but tests/legacy declare(s) entries; is the Rust runtime provider's lookup patch applied?"
            ),
            "{err:#}"
        );
        assert_eq!(
            legacy_list_gate(None, &symvers, "", &[planned(FeatureMode::Builtin)], None).unwrap(),
            0
        );
    }

    // Guard: the checks read vmlinux.symvers, else the kernel's
    // Module.symvers after the modules build, which is held to the same
    // rules.
    #[test]
    fn the_symvers_fall_back_to_the_kernels_module_symvers() {
        let dir = std::env::temp_dir().join(format!("lunar-symvers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(VMLINUX_SYMVERS), "").unwrap();
        let first = symvers_file(&dir, || panic!("no modules build with vmlinux.symvers"));
        assert_eq!(first.unwrap(), (VMLINUX_SYMVERS, false));
        fs::remove_file(dir.join(VMLINUX_SYMVERS)).unwrap();
        let err = symvers_file(&dir, || Ok(())).unwrap_err();
        assert_eq!(
            err.to_string(),
            "neither vmlinux.symvers nor Module.symvers exists in the output directory"
        );
        let runtime = crate::build::rust_runtime::lunar();
        let lookup = &runtime.declared.legacy_lookup;
        let (name, fallback) = symvers_file(&dir, || {
            let row = format!("0x0badcafe\t{lookup}\tvmlinux\tEXPORT_SYMBOL\t\n");
            fs::write(dir.join(MODULE_SYMVERS), row)?;
            Ok(())
        })
        .unwrap();
        assert_eq!((name, fallback), (MODULE_SYMVERS, true));
        // The legacy list gate fed the fallback refuses the exported lookup,
        // with a list of no entries and without a list.
        for list in [Some(Vec::new()), None] {
            let err = legacy_list_gate(list, &dir.join(name), "", &[], Some(&runtime)).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("the kernel exports {lookup}")),
                "{err:#}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_crc_pin_gate_knows_the_contributors_and_the_nested_features() {
        let base =
            std::env::temp_dir().join(format!("lunar-contributor-pins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let vendor = base.join("vendor");
        let staged = crate::build::staged::StagedView::single(&vendor, Vec::new());
        let manifest = "name = \"Fixture\"\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n";
        let config = "[enable]\ntitle = \"Pins\"\n";
        let load = |id: &str, build: &str, sources: &[&str]| {
            let dir = vendor.join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("manifest.toml"), manifest).unwrap();
            fs::write(dir.join("config.toml"), config).unwrap();
            fs::write(dir.join("README.md"), "# Pins\n\nA fixture.\n").unwrap();
            fs::write(dir.join("build.toml"), build).unwrap();
            for source in sources {
                fs::write(dir.join(source), "int x;\n").unwrap();
            }
            feature::load_v2(
                &dir,
                id,
                false,
                crate::build::manifest::Vendors::OnDisk { runtime: None },
                &Default::default(),
            )
            .unwrap()
        };
        let object = "[[object]]\nname = \"host\"\nsources = [\"main.c\"]\nwhen = \"enable\"\n";
        let host = load("core/host", object, &["main.c"]);
        let nested = load("core/host/sub", object, &["main.c"]);
        let ext = load(
            "oem/ext",
            "contribute = [\n  { host = \"core/host\", object = \"host\", sources = [\"callbacks.c\"], when = \"enable\" },\n]\n",
            &["callbacks.c"],
        );
        let planned = |spec: &feature::FeatureSpec, mode| feature::PlannedFeature {
            spec: spec.clone(),
            mode,
            layer_config: false,
        };
        for mode in [FeatureMode::Builtin, FeatureMode::Module] {
            let all = [
                planned(&host, mode),
                planned(&ext, mode),
                planned(&nested, mode),
            ];
            let scope = pin_scope(&all, mode, "core/host", &staged);
            assert_eq!(
                scope.contributors,
                [("oem/ext".to_string(), vendor.join("oem/ext"))]
            );
            // Kbuild links the module object host.o from the parts; built-in objects
            // are not linked.
            if mode == FeatureMode::Module {
                assert_eq!(
                    scope.linked,
                    [(PathBuf::from("host.o"), ["oem/ext".to_string()].into())].into()
                );
            } else {
                assert!(scope.linked.is_empty());
            }
            assert_eq!(scope.nested, [PathBuf::from("sub")]);
            assert!(pin_scope(&all, mode, "oem/ext", &staged).nested.is_empty());
            // A contributor planned in the other mode is not built into this host.
            let other = if mode == FeatureMode::Module {
                FeatureMode::Builtin
            } else {
                FeatureMode::Module
            };
            let apart = [planned(&host, mode), planned(&ext, other)];
            assert!(
                pin_scope(&apart, mode, "core/host", &staged)
                    .contributors
                    .is_empty()
            );
            // A nested feature planned in the other mode is staged elsewhere: its
            // directory below this one, if any, is not its own.
            let apart = [planned(&host, mode), planned(&nested, other)];
            assert!(
                pin_scope(&apart, mode, "core/host", &staged)
                    .nested
                    .is_empty()
            );
            // A contributor has no directory of its own, wherever its ID lies.
            let below = load(
                "core/host/extra",
                "contribute = [\n  { host = \"oem/ext\", object = \"host\", sources = [\"callbacks.c\"], when = \"enable\" },\n]\n",
                &["callbacks.c"],
            );
            let with = [planned(&host, mode), planned(&below, mode)];
            assert!(
                pin_scope(&with, mode, "core/host", &staged)
                    .nested
                    .is_empty()
            );
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn module_external_imports_round_trip_through_dist() {
        let dir = scratch_dir("external-imports");
        let modules = dir.join(modcheck::MODULES_DIR);
        fs::create_dir_all(&modules).unwrap();
        let module = modcheck::synth::build(&modcheck::synth::Synthetic {
            undefined: vec!["stock_symbol"],
            versions: vec![(0x77, "stock_symbol")],
            modinfo: vec!["depends=stock_provider"],
            ..Default::default()
        });
        let imports = "0x77\tstock_symbol\tstock_provider\tEXPORT_SYMBOL\t\n";
        write_module_dist(&modules.join("consumer.ko"), &module, imports).unwrap();

        let sidecar = modules.join("consumer.ko.imports.symvers");
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), imports);
        let exports = BTreeMap::new();
        let reports = modcheck::check_dir(&dir, &exports, None).unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].passed(), "{reports:?}");
        assert_eq!(reports[0].module_symbols, ["stock_symbol"]);

        fs::remove_file(sidecar).unwrap();
        let reports = modcheck::check_dir(&dir, &exports, None).unwrap();
        assert_eq!(reports[0].unresolved, ["stock_symbol"]);
    }

    #[test]
    fn autofdo_profile_gets_a_path_that_only_changes_with_its_content() {
        let root = scratch_dir("autofdo");
        let home = Home::new(root.join("home"));
        let vars = BTreeMap::from([
            ("LLVM".to_string(), "1".to_string()),
            (
                AUTOFDO_VAR.to_string(),
                "$(srctree)/gki/aarch64/afdo/kernel.afdo".to_string(),
            ),
        ]);
        let place = |build: &str, content: &str| {
            let src = root.join(build).join("src");
            fs::create_dir_all(src.join("gki/aarch64/afdo")).unwrap();
            fs::write(src.join("gki/aarch64/afdo/kernel.afdo"), content).unwrap();
            stable_autofdo_profile(&home, &src, &vars).unwrap()
        };
        let first = place("a", "f:100:10\n");
        let second = place("b", "f:100:10\n");
        let changed = place("c", "f:900:90\n");
        assert_eq!(first, second);
        assert_eq!(first["LLVM"], "1");
        let path = PathBuf::from(&first[AUTOFDO_VAR]);
        assert!(path.starts_with(root.join("home").join(AUTOFDO_CACHE)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "f:100:10\n");
        assert_ne!(first[AUTOFDO_VAR], changed[AUTOFDO_VAR]);

        // A missing profile or another form of the variable stays as configured.
        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(stable_autofdo_profile(&home, &empty, &vars).unwrap(), vars);
        let other = BTreeMap::from([(AUTOFDO_VAR.to_string(), "/abs/kernel.afdo".to_string())]);
        assert_eq!(
            stable_autofdo_profile(&home, &empty, &other).unwrap(),
            other
        );
    }

    #[test]
    fn protected_exports_are_deleted_only_when_listed_and_present() {
        let dir = scratch_dir("protected");
        fs::create_dir_all(dir.join("android")).unwrap();
        fs::write(dir.join("android/abi_gki_protected_exports_aarch64"), "x").unwrap();
        assert!(delete_protected(&dir, &[]).unwrap().is_empty());
        assert!(
            dir.join("android/abi_gki_protected_exports_aarch64")
                .exists()
        );
        let listed = [
            "android/abi_gki_protected_exports_aarch64".to_string(),
            "android/abi_gki_protected_exports_x86_64".to_string(),
        ];
        assert_eq!(
            delete_protected(&dir, &listed).unwrap(),
            ["android/abi_gki_protected_exports_aarch64"]
        );
        assert!(
            !dir.join("android/abi_gki_protected_exports_aarch64")
                .exists()
        );
    }

    #[test]
    fn signing_keys_live_in_one_directory_per_name() {
        let home = Home::new(scratch_dir("keys"));
        assert!(!key_exists(&home, "module_signing").unwrap());
        let dir = key_dir(&home, "module_signing-android16-6.12").unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(KEY_FILE), "key").unwrap();
        assert!(key_exists(&home, "module_signing-android16-6.12").unwrap());
        assert!(!key_exists(&home, "module_signing").unwrap());
    }

    #[test]
    fn copy_tree_copies_nested_files() {
        let dir = scratch_dir("copy-tree");
        fs::create_dir_all(dir.join("from/a")).unwrap();
        fs::write(dir.join("from/base"), "1").unwrap();
        fs::write(dir.join("from/a/qcom"), "2").unwrap();
        copy_tree(&dir.join("from"), &dir.join("to/symbols")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("to/symbols/base")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(dir.join("to/symbols/a/qcom")).unwrap(),
            "2"
        );
    }

    #[test]
    fn ccache_stats_parse_and_delta() {
        let text = "Cacheable calls: 3\n---lunar-stats---\ndirect_cache_hit\t2\ncache_miss\t5\nfiles_in_cache\t10\nstats_updated_timestamp\t1700000000\nbad\tx\n";
        let after = parse_ccache_stats(text);
        assert_eq!(after["direct_cache_hit"], 2);
        assert!(!after.contains_key("bad"));
        let before = parse_ccache_stats("---lunar-stats---\ndirect_cache_hit\t1\ncache_miss\t1\n");
        let setup = CcacheSetup {
            dir: PathBuf::from("/c"),
            max_size: "5G".to_string(),
        };
        let record = ccache_record(&setup, before, after);
        assert_eq!(record.hits, 1);
        assert_eq!(record.misses, 4);
        assert_eq!(record.hit_rate, Some(0.2));
        assert!(
            !ccache_record(&setup, BTreeMap::new(), BTreeMap::new())
                .hit_rate
                .is_some()
        );
    }

    #[test]
    fn oom_detection_and_job_halving() {
        assert!(is_oom_log("clang\nKilled\nmake: *** Error 2"));
        assert!(is_oom_log("make: *** [x] Error 137"));
        assert!(!is_oom_log("error: use of undeclared identifier"));
        assert_eq!(halve_jobs(8), 4);
        assert_eq!(halve_jobs(3), 1);
        assert_eq!(halve_jobs(1), 1);
    }

    #[test]
    fn module_make_arguments() {
        let vars = vec![
            (
                "KCFLAGS".to_string(),
                "-ffile-prefix-map=/lunar/src=.".to_string(),
            ),
            ("TZ".to_string(), "UTC".to_string()),
        ];
        let dir = Path::new("/lunar/mod/lunar_info");
        let kcflags = module_kcflags(&vars, dir);
        assert_eq!(
            kcflags,
            "-ffile-prefix-map=/lunar/src=. -ffile-prefix-map=/lunar/mod/lunar_info=."
        );
        assert_eq!(
            module_kcflags(&[], dir),
            "-ffile-prefix-map=/lunar/mod/lunar_info=."
        );
        let module = ModuleSource {
            name: "lunar_info".to_string(),
            dir: PathBuf::from("/h/mod/lunar_info"),
            config: vec!["CONFIG_LUNAR_CORE_INFO=m".to_string()],
            external_imports: Vec::new(),
            stock_symvers: Vec::new(),
            members: Default::default(),
        };
        assert_eq!(
            module_make_args(&module, dir, &kcflags, &[], 8),
            [
                "M=/lunar/mod/lunar_info",
                "CONFIG_LUNAR_CORE_INFO=m",
                &format!("KCFLAGS={kcflags}"),
                "-j8",
                "modules"
            ]
        );
        let module = ModuleSource {
            external_imports: vec![PathBuf::from(
                "contrib/oems/test/abi/external-imports.symvers",
            )],
            ..module
        };
        let args = module_make_args(
            &module,
            dir,
            "",
            &[
                PathBuf::from("/lunar/mod/a/Module.symvers"),
                PathBuf::from("/lunar/mod/b/Module.symvers"),
            ],
            2,
        );
        assert!(args.contains(&format!(
            "KBUILD_EXTRA_SYMBOLS=/lunar/mod/a/Module.symvers /lunar/mod/b/Module.symvers {}/contrib/oems/test/abi/external-imports.symvers",
            dir.display()
        )));
        // The stock providers' symbol versions come after the earlier
        // modules and before the feature's own imports.
        let module = ModuleSource {
            stock_symvers: vec![PathBuf::from("stock-symvers/hwid.symvers")],
            ..module
        };
        let args = module_make_args(
            &module,
            dir,
            "",
            &[PathBuf::from("/lunar/mod/a/Module.symvers")],
            2,
        );
        assert!(args.contains(&format!(
            "KBUILD_EXTRA_SYMBOLS=/lunar/mod/a/Module.symvers {0}/stock-symvers/hwid.symvers {0}/contrib/oems/test/abi/external-imports.symvers",
            dir.display()
        )));
        let only_stock = ModuleSource {
            external_imports: Vec::new(),
            ..module
        };
        assert!(
            module_make_args(&only_stock, dir, "", &[], 2).contains(&format!(
                "KBUILD_EXTRA_SYMBOLS={}/stock-symvers/hwid.symvers",
                dir.display()
            ))
        );
    }

    fn view() -> View {
        container_view(&Mounts {
            src: PathBuf::from("/s"),
            out: PathBuf::from("/o"),
            toolchains: Vec::new(),
            ccache: Some(PathBuf::from("/c")),
            modules: None,
            home: PathBuf::from("/h"),
            tmp: PathBuf::from("/t"),
        })
    }

    #[test]
    fn build_environment_is_pinned() {
        let setup = CcacheSetup {
            dir: PathBuf::from("/c"),
            max_size: "5G".to_string(),
        };
        let env: BTreeMap<String, String> = build_env(
            &view(),
            "lunar",
            1_700_000_000,
            "Tue Nov 14 22:13:20 UTC 2023",
            Some(&setup),
            false,
        )
        .into_iter()
        .collect();
        assert_eq!(env["KBUILD_BUILD_USER"], "lunar");
        assert_eq!(env["KBUILD_BUILD_HOST"], "lunar-build");
        assert_eq!(env["SOURCE_DATE_EPOCH"], "1700000000");
        assert_eq!(
            env["KCFLAGS"],
            "-ffile-prefix-map=/lunar/src=. -ffile-prefix-map=/lunar/out=."
        );
        assert_eq!(
            env["CC_COMPAT"],
            "ccache clang -ffile-prefix-map=/lunar/src=. -ffile-prefix-map=/lunar/out=."
        );
        assert_eq!(env["CCACHE_DIR"], "/lunar/ccache");
        assert_eq!(env["CCACHE_BASEDIR"], "/lunar");
        assert_eq!(env["CCACHE_NOHASHDIR"], "true");
        assert_eq!(env["CCACHE_COMPILERCHECK"], "content");
        assert_eq!(env["CCACHE_MAXSIZE"], "5G");
        assert!(!env.contains_key("BUILD_NUMBER"));
        let plain: BTreeMap<String, String> = build_env(&view(), "lunar", 1, "t", None, false)
            .into_iter()
            .collect();
        assert!(!plain.contains_key("CCACHE_DIR"));
        assert!(!plain.contains_key("LIBCLANG_PATH"));
        // The identity follows the release name, whatever it is.
        let named: BTreeMap<String, String> = build_env(&view(), "acmeos", 1, "t", None, false)
            .into_iter()
            .collect();
        assert_eq!(named["KBUILD_BUILD_USER"], "acmeos");
        assert_eq!(named["KBUILD_BUILD_HOST"], "acmeos-build");
    }

    #[test]
    fn libclang_path_points_at_the_prebuilt_clang() {
        let mounts = Mounts {
            src: PathBuf::from("/s"),
            out: PathBuf::from("/o"),
            toolchains: vec![(
                "clang".to_string(),
                PathBuf::from("/cache/clang/abc-clang-r584948c"),
            )],
            ccache: None,
            modules: None,
            home: PathBuf::from("/h"),
            tmp: PathBuf::from("/t"),
        };
        let view = container_view(&mounts);
        let clang = view.toolchain("clang").unwrap().to_path_buf();
        for host in [false, true] {
            let env: BTreeMap<String, String> = build_env(&view, "lunar", 1, "t", None, host)
                .into_iter()
                .collect();
            assert_eq!(
                env["LIBCLANG_PATH"],
                clang.join("lib").display().to_string()
            );
        }
    }

    /// Fake steps of the module groups: every call is recorded with its
    /// input. The DDK "builds" each group's `replaces` in their order; the
    /// second pass writes a new certificate when `new_key`; the Image
    /// holds every blob unless `drop_blob`.
    #[derive(Default)]
    struct FakeGroups {
        calls: Vec<String>,
        new_key: bool,
        drop_blob: bool,
        /// The record step leaves `bt` out of `embedded`.
        unrecorded_bt: bool,
        passes: u32,
    }

    impl FakeGroups {
        /// The msm and DDK builds that ran.
        fn builds(&self) -> usize {
            self.calls.iter().filter(|c| c.starts_with("build")).count()
        }
    }

    impl GroupSteps for FakeGroups {
        fn build(
            &mut self,
            jobs: &[modgroup::GroupJob],
            first: &LoadedSet,
        ) -> Result<(Vec<modgroup::BuiltGroup>, Vec<modgroup::GroupRecord>)> {
            let dirs: Vec<&str> = jobs.iter().map(|j| j.dir.as_str()).collect();
            self.calls.push(format!(
                "build {} against {}",
                dirs.join(" "),
                first.meta.name
            ));
            let built = jobs
                .iter()
                .map(|job| modgroup::BuiltGroup {
                    dir: job.dir.clone(),
                    name: job.manifest.id.clone(),
                    members: job
                        .manifest
                        .replaces
                        .iter()
                        .map(|m| (m.clone(), m.as_bytes().to_vec()))
                        .collect(),
                    computed: modgroup::ddk::Computed::default(),
                    msm: BTreeMap::new(),
                })
                .collect();
            Ok((built, Vec::new()))
        }

        fn sign(&mut self, products: &[embed::Product]) -> Result<Vec<SignedModule>> {
            let names: Vec<String> = products
                .iter()
                .map(|p| format!("{}:{}", p.group, p.name))
                .collect();
            self.calls.push(format!("sign {}", names.join(" ")));
            Ok(products
                .iter()
                .map(|p| SignedModule {
                    name: p.name.clone(),
                    group: p.group.clone(),
                    raw_sha256: String::new(),
                    sha256: String::new(),
                    size: 0,
                    zst: format!("<zst {}>", p.name).into_bytes(),
                })
                .collect())
        }

        fn embed(
            &mut self,
            _built: &[modgroup::BuiltGroup],
            signed: &[SignedModule],
        ) -> Result<(Vec<EmbedOutput>, Vec<EmbeddedRecord>)> {
            self.calls.push("embed".to_string());
            let output = EmbedOutput {
                plugin: "module-swap".to_string(),
                from: "vendor:lunar".to_string(),
                vendor: "lunar".to_string(),
                features: vec!["core/module_swap".to_string()],
                blobs: signed
                    .iter()
                    .map(|m| ("core/module_swap".to_string(), m.name.clone()))
                    .collect(),
                record: Some(serde_json::json!({ "sets": 1 })),
                warnings: vec!["2 stock modules have no table entry".to_string()],
                log: None,
            };
            let embedded = signed
                .iter()
                .filter(|m| !(self.unrecorded_bt && m.name == "bt"))
                .map(|m| EmbeddedRecord {
                    feature: "core/module_swap".to_string(),
                    module: m.name.clone(),
                    group: embed::EmbeddedGroup {
                        id: m.group.clone(),
                        name: String::new(),
                    },
                    raw_sha256: String::new(),
                    sha256: String::new(),
                    size: 0,
                    zst_sha256: String::new(),
                    zst_size: 0,
                    plugin: "module-swap".to_string(),
                    from: "vendor:lunar".to_string(),
                    revision: String::new(),
                    origin: "locked".to_string(),
                })
                .collect();
            Ok((vec![output], embedded))
        }

        fn certificate(&mut self) -> Result<String> {
            self.calls.push("certificate".to_string());
            Ok(if self.new_key && self.passes > 0 {
                "new".to_string()
            } else {
                "old".to_string()
            })
        }

        fn pass2(&mut self, embedded: usize) -> Result<()> {
            self.calls.push(format!("pass2 {embedded}"));
            self.passes += 1;
            Ok(())
        }

        fn image(&mut self) -> Result<Vec<u8>> {
            self.calls.push("image".to_string());
            let mut image = b"Image".to_vec();
            for name in ["net0", "net_utils", "bt"] {
                if self.drop_blob && name == "bt" {
                    continue;
                }
                image.extend(format!("<zst {name}>").into_bytes());
            }
            Ok(image)
        }
    }

    /// The groups of the tests: a source repository group whose DDK order
    /// puts its dependency first, and an indexed group of the vendor
    /// repository (no origin), each with its vendor.
    fn fake_groups() -> Vec<(modgroup::GroupJob, String)> {
        use crate::build::embed::tests::group_job;
        let mut wlan = group_job("groups/demo/wifi", "wifi", &["net_utils", "net0"]);
        wlan.origin = Some(modgroup::GroupOrigin {
            vendor: "qcom".to_string(),
            branch: "android14-6.1".to_string(),
            commit: "1".repeat(40),
            path: "wifi".to_string(),
            clone: PathBuf::from("/clones/qcom"),
        });
        vec![
            (wlan, "qcom".to_string()),
            (group_job("drivers/bt", "bt", &["bt"]), "lunar".to_string()),
        ]
    }

    fn fake_sets(dir: &Path) -> Vec<LoadedSet> {
        let home = Home::new(dir.join("home"));
        let names = crate::build::embed::tests::synthetic_sets(&home, false);
        embed::read_sets(&home, &names).unwrap()
    }

    fn run_groups(
        groups: &[(modgroup::GroupJob, String)],
        sets: &[LoadedSet],
        steps: &mut FakeGroups,
    ) -> (Result<GroupsDone>, Vec<String>, Vec<String>) {
        let mut phases = Phases(Vec::new());
        let mut warnings = Vec::new();
        let done = embed_groups(groups, sets, steps, &mut phases, &mut warnings);
        let names = phases.0.iter().map(|p| p.name.clone()).collect();
        (done, names, warnings)
    }

    #[test]
    fn members_are_signed_by_group_id_and_normalized_name_after_their_dependency_build() {
        let built: Vec<modgroup::BuiltGroup> = [
            (
                "groups/demo/wifi",
                "wifi",
                &["net_utils", "net-pool", "net0"][..],
            ),
            ("drivers/bt", "bt", &["btpower", "bt_fm"][..]),
        ]
        .iter()
        .map(|(dir, name, members)| modgroup::BuiltGroup {
            dir: dir.to_string(),
            name: name.to_string(),
            members: members
                .iter()
                .map(|m| (m.to_string(), Vec::new()))
                .collect(),
            computed: modgroup::ddk::Computed::default(),
            msm: BTreeMap::new(),
        })
        .collect();
        let order: Vec<String> = sign_order(&built)
            .iter()
            .map(|p| format!("{}:{}", p.group, p.name))
            .collect();
        assert_eq!(
            order,
            [
                "drivers/bt:bt_fm",
                "drivers/bt:btpower",
                "groups/demo/wifi:net0",
                "groups/demo/wifi:net-pool",
                "groups/demo/wifi:net_utils",
            ]
        );
        // The DDK keeps its dependency order.
        assert_eq!(built[0].members[0].0, "net_utils");
    }

    #[test]
    fn groups_are_built_signed_embedded_and_built_again_in_that_order() {
        let dir = scratch_dir("groups-order");
        let sets = fake_sets(&dir);
        let groups = fake_groups();
        let mut steps = FakeGroups::default();
        let (done, phases, warnings) = run_groups(&groups, &sets, &mut steps);
        let done = done.unwrap();
        assert_eq!(
            steps.calls,
            [
                "build groups/demo/wifi drivers/bt against set-b",
                // The indexed group is signed like the source one.
                "sign drivers/bt:bt groups/demo/wifi:net0 groups/demo/wifi:net_utils",
                "embed",
                "certificate",
                "pass2 3",
                "certificate",
                "image",
            ]
        );
        assert_eq!(phases, ["module-groups", "sign", "embed", "build-pass2"]);
        assert_eq!(done.module_groups.map(|g| g.len()), Some(0));
        assert_eq!(done.embedded.len(), 3);
        assert!(done.embedded.iter().any(|e| e.group.id == "drivers/bt"));
        assert_eq!(
            done.embed_plugins["module-swap"].record,
            Some(serde_json::json!({ "sets": 1 }))
        );
        // The warnings of round 2 go to the build's.
        assert_eq!(
            warnings,
            ["plugin module-swap (vendor:lunar): 2 stock modules have no table entry"]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn without_groups_neither_round_2_nor_the_second_pass_runs() {
        let dir = scratch_dir("groups-none");
        let sets = fake_sets(&dir);
        // A build of generated text only: round 1 runs, and its plugin's
        // warnings go to the build's.
        let mut warnings = Vec::new();
        let mut round_one = || {
            FakeGroups::default()
                .embed(&[], &[])
                .map(|(outputs, _)| outputs)
        };
        embed_first(&mut round_one, &mut warnings).unwrap();
        let mut steps = FakeGroups::default();
        let mut phases = Phases(Vec::new());
        let done = embed_groups(&[], &sets, &mut steps, &mut phases, &mut warnings).unwrap();
        assert!(steps.calls.is_empty(), "{:?}", steps.calls);
        assert!(phases.0.is_empty());
        assert!(done.module_groups.is_none() && done.embedded.is_empty());
        assert_eq!(
            warnings,
            ["plugin module-swap (vendor:lunar): 2 stock modules have no table entry"]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_certificate_changed_by_the_second_pass_fails_the_build() {
        let dir = scratch_dir("groups-key");
        let sets = fake_sets(&dir);
        let mut steps = FakeGroups {
            new_key: true,
            ..FakeGroups::default()
        };
        let (done, _, _) = run_groups(&fake_groups(), &sets, &mut steps);
        let err = done.err().expect("a new key fails the build").to_string();
        assert_eq!(
            err,
            "certs/signing_key.x509 changed during the second Image pass; the embedded modules are signed with the old key"
        );
        assert!(!steps.calls.contains(&"image".to_string()));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_blob_missing_from_the_final_image_fails_the_build() {
        let dir = scratch_dir("groups-image");
        let sets = fake_sets(&dir);
        let mut steps = FakeGroups {
            drop_blob: true,
            ..FakeGroups::default()
        };
        let (done, phases, _) = run_groups(&fake_groups(), &sets, &mut steps);
        let err = done
            .err()
            .expect("a missing blob fails the build")
            .to_string();
        assert!(
            err.contains("the blob of bt is not in the final Image"),
            "{err}"
        );
        assert!(!phases.contains(&"build-pass2".to_string()));
        // Every signed blob is required, also one the record step leaves
        // out.
        let mut steps = FakeGroups {
            drop_blob: true,
            unrecorded_bt: true,
            ..FakeGroups::default()
        };
        let (done, _, _) = run_groups(&fake_groups(), &sets, &mut steps);
        let err = done
            .err()
            .expect("a missing blob fails the build without its record")
            .to_string();
        assert!(
            err.contains("the blob of bt is not in the final Image"),
            "{err}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_malformed_first_or_later_set_stops_the_build_before_any_msm_or_ddk_build() {
        let dir = scratch_dir("groups-sets");
        let home = Home::new(dir.join("home"));
        let names = crate::build::embed::tests::synthetic_sets(&home, true);
        let source: Source = toml::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../templates/project/sources/android14-6.1.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        let groups = fake_groups();
        let later = names.clone();
        let first = vec![names[1].clone(), names[0].clone(), names[2].clone()];
        for sets in [later, first] {
            let mut steps = FakeGroups::default();
            let mut known = || -> Result<crate::build::KnownSet> { Ok(Box::new(|_| false)) };
            let result = crate::build::Prepared::check(
                &home,
                &source,
                groups.iter().map(|(g, _)| g.clone()).collect(),
                &sets,
                &mut known,
            )
            .and_then(|prepared| {
                let mut phases = Phases(Vec::new());
                embed_groups(
                    &groups,
                    &prepared.sets,
                    &mut steps,
                    &mut phases,
                    &mut Vec::new(),
                )
            });
            let err = result.err().expect("a malformed set stops the build");
            assert_eq!(
                format!("{err:#}"),
                "module set set-a: cannot parse system_dlkm/radio.ko: __versions has 1 bytes, which is not a multiple of 64"
            );
            assert_eq!(steps.builds(), 0, "{:?}", steps.calls);
            assert!(steps.calls.is_empty(), "{:?}", steps.calls);
        }
        let _ = fs::remove_dir_all(dir);
    }
}
