// SPDX-License-Identifier: Apache-2.0
//! Building a group: the msm tree cache and the members, a line-by-line
//! rewrite of the `ddk.py` reference script (Kleaf's `ddk_module` done with
//! plain make), plus the CRC sources of the stock providers (`ipam_crc.py`
//! and the hwid stub).
//!
//! The functions at the top are pure (Kbuild text, Kconfig comparison,
//! cache key); the rest runs make through the build's runner.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{CLD_BZL_NAMES, GroupJob, INCLUDE_DIR, MemberSpec};
use crate::build::bzl::{self, Value};
use crate::build::external;
use crate::build::pipeline::{self, Env, Job};
use crate::build::stock_symbols::stock_symvers;
use crate::infra::runner::{Mounts, RunOutcome, RunSpec, RunnerKind, View};
use crate::source::content;

pub const MSM_CACHE: &str = "cache/msm";
const COMPLETE_MARKER: &str = ".lunar-msm-complete";
const CONSTANTS_FILE: &str = "build.config.constants";
const MODULE_SYMVERS: &str = "Module.symvers";
const MERGE_CONFIG: &str = "scripts/kconfig/merge_config.sh";
/// The include directories and defines of ipam's own DDK rule,
/// transcribed from `ipam_crc.py` (relative to the dataipa root).
const IPA: &str = "drivers/platform/msm";
const IPAM_INCLUDES: &[&str] = &[
    "include",
    "include/linux",
    "include/uapi",
    "gsi",
    "gsi/gsihal",
    "ipa",
    "ipa/ipa_test_module",
    "ipa/ipa_v3",
    "ipa/ipa_v3/ipahal",
    "ipa/ipa_clients",
];

// ---------------------------------------------------------------- pure parts

/// Non-comment lines of a `.config` / `auto.conf`.
fn conf_lines(text: &str) -> BTreeSet<&str> {
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// The kernel symbols a member's Kconfig changed (`module_config` of
/// ddk.py): a line of the kernel's `auto.conf` missing from the module's,
/// or a symbol the kernel `.config` leaves unset (`# CONFIG_X is not set`)
/// that the module's `auto.conf` sets. A member's Kconfig must only add.
pub fn kernel_symbols_changed(kernel: &str, kernel_config: &str, module: &str) -> Vec<String> {
    let name = |line: &str| line.split_once('=').map_or(line, |(k, _)| k).to_string();
    let module_lines = conf_lines(module);
    let mut changed: BTreeSet<String> = conf_lines(kernel)
        .into_iter()
        .filter(|line| !module_lines.contains(line))
        .map(name)
        .collect();
    let unset: BTreeSet<&str> = kernel_config
        .lines()
        .filter_map(|l| l.strip_prefix("# ")?.strip_suffix(" is not set"))
        .collect();
    changed.extend(
        module_lines
            .iter()
            .map(|line| name(line))
            .filter(|symbol| unset.contains(symbol.as_str())),
    );
    changed.into_iter().collect()
}

/// The `#define CONFIG_*` lines the member's Kconfig added, sorted, for
/// `.ddk/autoconf.h`.
pub fn module_autoconf(kernel_h: &str, module_h: &str) -> String {
    let kernel: BTreeSet<&str> = kernel_h
        .lines()
        .filter(|l| l.starts_with("#define CONFIG_"))
        .collect();
    let added: BTreeSet<&str> = module_h
        .lines()
        .filter(|l| l.starts_with("#define CONFIG_") && !kernel.contains(l))
        .collect();
    added.into_iter().map(|l| format!("{l}\n")).collect()
}

pub fn config_values(auto_conf: &str) -> BTreeMap<String, String> {
    conf_lines(auto_conf)
        .into_iter()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A member's package as ddk.py's `spec()` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub kconfig: String,
    pub defconfig: String,
    pub srcs: Vec<String>,
    /// CONFIG symbol, sources when y/m, sources otherwise.
    pub cond: Vec<(String, Vec<String>, Vec<String>)>,
    pub includes: Vec<String>,
    pub copts: Vec<String>,
}

pub fn platform_package(member: &MemberSpec, target: &str) -> Result<Package> {
    let kdir = member
        .kdir
        .as_deref()
        .ok_or_else(|| anyhow!("member {} has no kdir", member.name))?;
    Ok(Package {
        kconfig: format!("{kdir}/Kconfig"),
        defconfig: format!("{kdir}/{target}_gki_defconfig"),
        srcs: member.sources.clone(),
        cond: member
            .cond
            .iter()
            .map(|c| (c.config.clone(), c.on.clone(), c.off.clone()))
            .collect(),
        includes: member.include_dirs.clone(),
        copts: Vec::new(),
    })
}

fn strings(value: Option<&Value>, what: &str) -> Result<Vec<String>> {
    value
        .and_then(Value::strings)
        .ok_or_else(|| anyhow!("{what}: expected a list of strings"))
}

/// cld's package from the eight literal assignments of its bzl file
/// (`cld_spec` of ddk.py).
pub fn bzl_package(text: &str, target: &str, chipset: &str) -> Result<Package> {
    let d = bzl::parse(text, CLD_BZL_NAMES).map_err(|err| anyhow!("{err}"))?;
    let chipsets = strings(
        d["_target_chipset_map"].get_str(target),
        &format!("_target_chipset_map[{target}]"),
    )?;
    if !chipsets.iter().any(|c| c == chipset) {
        bail!("_target_chipset_map[{target}] does not list {chipset}");
    }
    let hw = d["_chipset_hw_map"]
        .get_str(chipset)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("_chipset_hw_map has no string for {chipset}"))?
        .to_string();
    let mut includes = strings(
        d["_chipset_header_map"].get_str(chipset),
        &format!("_chipset_header_map[{chipset}]"),
    )?;
    includes.extend(strings(
        d["_hw_header_map"].get_str(&hw),
        &format!("_hw_header_map[{hw}]"),
    )?);
    includes.extend(strings(d.get("_fixed_ipaths"), "_fixed_ipaths")?);
    includes.push(".".to_string());
    let mut copts = Vec::new();
    for include in strings(d.get("_fixed_includes"), "_fixed_includes")? {
        copts.push("-include".to_string());
        copts.push(format!("$(src)/{include}"));
    }
    copts.extend(
        [
            "-Wunused-but-set-parameter",
            "-include",
            "$(src)/.ddk/grep_defines.h",
        ]
        .map(str::to_string),
    );
    let srcs = strings(d.get("_fixed_srcs"), "_fixed_srcs")?
        .into_iter()
        .filter(|s| s.ends_with(".c"))
        .collect();
    let mut cond = Vec::new();
    for (key, branches) in d["_conditional_srcs"]
        .as_dict()
        .ok_or_else(|| anyhow!("_conditional_srcs: expected a dict"))?
    {
        let key = key
            .as_str()
            .ok_or_else(|| anyhow!("_conditional_srcs: keys must be strings"))?;
        let branch = |flag: bool| -> Result<Vec<String>> {
            match branches.get(&Value::Bool(flag)) {
                None => Ok(Vec::new()),
                Some(list) => list
                    .strings()
                    .ok_or_else(|| anyhow!("_conditional_srcs[{key}][{flag}]: expected strings")),
            }
        };
        cond.push((key.to_string(), branch(true)?, branch(false)?));
    }
    Ok(Package {
        kconfig: "Kconfig".to_string(),
        defconfig: format!("configs/{target}_gki_{chipset}_defconfig"),
        srcs,
        cond,
        includes,
        copts,
    })
}

/// The objects of a member: srcs plus the branch of each conditional
/// chosen by the member's configuration (`y`/`m` take the True branch),
/// only `.c` files, as `.o`, first occurrence kept.
pub fn objects(package: &Package, cfg: &BTreeMap<String, String>) -> Vec<String> {
    let mut all: Vec<&String> = package.srcs.iter().collect();
    for (key, on, off) in &package.cond {
        let enabled = matches!(cfg.get(key).map(String::as_str), Some("y" | "m"));
        all.extend(if enabled { on } else { off });
    }
    let mut seen = BTreeSet::new();
    all.into_iter()
        .filter_map(|s| s.strip_suffix(".c"))
        .map(|s| format!("{s}.o"))
        .filter(|o| seen.insert(o.clone()))
        .collect()
}

/// The Kbuild ddk.py's `write_kbuild` writes.
pub fn kbuild(name: &str, package: &Package, objs: &[String], extra_inc: &[String]) -> String {
    let inc: Vec<String> = package
        .includes
        .iter()
        .map(|i| format!("-I$(src)/{i}"))
        .chain(extra_inc.iter().map(|i| format!("-I{i}")))
        .collect();
    let objects: Vec<String> = objs.iter().map(|o| format!("\t{o}")).collect();
    format!(
        "# generated by lunar (ddk)\nobj-m := {name}.o\n{name}-y := \\\n{}\nccflags-y += {}\nccflags-y += -include $(src)/.ddk/autoconf.h {}\n",
        objects.join(" \\\n"),
        inc.join(" "),
        package.copts.join(" ")
    )
}

/// `.ddk/grep_defines.h`: one define per pattern found in its file of the
/// msm tree. `read` returns the file's text (lossy), `None` when missing.
pub fn grep_defines(
    greps: &[super::Grep],
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let mut out = String::new();
    for grep in greps {
        let text = read(&grep.file)
            .ok_or_else(|| anyhow!("{} does not exist in the msm tree", grep.file))?;
        if text.contains(&grep.pattern) {
            out.push_str(&format!("#define {} (1)\n", grep.flag));
        }
    }
    Ok(out)
}

/// The `#SYMVER <symbol> <crc>` lines of a `.o.cmd` file.
pub fn parse_symver_lines(cmd: &str) -> BTreeMap<String, String> {
    cmd.lines()
        .filter_map(|line| {
            let mut parts = line.strip_prefix("#SYMVER ")?.split_whitespace();
            let symbol = parts.next()?;
            let crc = parts.next()?;
            crc.starts_with("0x")
                .then(|| (symbol.to_string(), crate::kmi::normalize_crc(crc)))
        })
        .collect()
}

/// `export ` dropped from the start of lines (dataipa's `.conf` files are
/// shell fragments).
pub fn strip_export(text: &str) -> String {
    text.lines()
        .map(|l| l.strip_prefix("export ").unwrap_or(l))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// The msm cache key: the tree, its configuration, the compiler and the
/// make arguments.
/// The cache key of an msm tree. The runner kind and container image are
/// part of it: a tree built on the host and one built in a container (or
/// in another image) see different host tools and must not be shared.
pub fn msm_key(
    commit: &str,
    clang_commit: &str,
    runner: (RunnerKind, &str),
    args: &[String],
    config: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        format!("msm {commit}\n"),
        format!("clang {clang_commit}\n"),
        format!("runner {}\n", runner.0.as_str()),
        format!("image {}\n", runner.1),
        format!("args {}\n", args.join(" ")),
        "config\n".to_string(),
        config.to_string(),
    ] {
        hasher.update(part.as_bytes());
    }
    content::hex(&hasher.finalize())[..16].to_string()
}

/// `CLANG_VERSION` of a `build.config.constants`.
pub fn constants_clang(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("CLANG_VERSION="))
        .map(|v| v.trim().trim_matches('"').to_string())
}

// ---------------------------------------------------------------- running

/// What the group steps need from the pipeline.
pub struct Ctx<'a> {
    pub env: &'a Env<'a>,
    pub job: &'a Job<'a>,
    pub logs: PathBuf,
    pub jobs: u32,
    /// `home` and `tmp` of the build's work directory.
    pub home_dir: PathBuf,
    pub tmp_dir: PathBuf,
}

impl Ctx<'_> {
    fn mounts(&self, src: &Path, out: &Path, modules: Option<&Path>) -> Mounts {
        Mounts {
            src: src.to_path_buf(),
            out: out.to_path_buf(),
            toolchains: self.job.toolchains.clone(),
            ccache: self.job.ccache.as_ref().map(|c| c.dir.clone()),
            modules: modules.map(Path::to_path_buf),
            home: self.home_dir.clone(),
            tmp: self.tmp_dir.clone(),
        }
    }

    fn vars(&self, view: &View) -> Vec<(String, String)> {
        pipeline::build_env(
            view,
            &self.job.release_name,
            self.job.source_date_epoch,
            &self.job.timestamp,
            self.job.ccache.as_ref(),
            matches!(self.env.runner, crate::infra::runner::Runner::Host(_)),
        )
    }

    fn make(&self, view: &View, out: &Path) -> Vec<String> {
        let mut argv = vec![
            "make".to_string(),
            "-C".to_string(),
            view.src.display().to_string(),
            format!("O={}", out.display()),
            format!("ARCH={}", self.job.source.arch),
        ];
        for (key, value) in &self.job.source.build.make_vars {
            argv.push(format!("{key}={value}"));
        }
        argv
    }

    fn run(
        &self,
        mounts: &Mounts,
        name: &str,
        argv: Vec<String>,
        extra_env: &[(String, String)],
    ) -> Result<RunOutcome> {
        let view = self.env.runner.view(mounts)?;
        let mut env = self.vars(&view);
        env.extend(extra_env.iter().cloned());
        let log = self.logs.join(format!("{name}.log"));
        let outcome = self.env.runner.run(
            mounts,
            &RunSpec {
                argv,
                env,
                workdir: None,
                log: Some(log.clone()),
                tee: false,
                capture: false,
                network: false,
            },
        )?;
        if !outcome.success() {
            return Err(pipeline::make_failure(
                name,
                outcome.exit_code,
                &log,
                &self.job.rerun,
            ));
        }
        Ok(outcome)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MsmRecord {
    pub commit: String,
    pub key: String,
    pub cache_hit: bool,
    pub seconds: f64,
    pub out: String,
    pub out_bytes: Option<u64>,
}

pub struct MsmTree {
    pub src: PathBuf,
    pub out: PathBuf,
    pub record: MsmRecord,
}

fn external_of<'a>(group: &'a GroupJob, id: &str) -> Result<&'a external::ExternalTree> {
    group.externals.get(id).ok_or_else(|| {
        anyhow!(
            "external {id} of group {} was not fetched",
            group.manifest.id
        )
    })
}

fn du(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            total += du(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

/// The msm tree configured and fully built once per cache key
/// (`msm_build.sh`): `<defconfig>`, `merge_config.sh -m` with the fragments,
/// `olddefconfig`, `make modules` (which builds vmlinux too with
/// MODVERSIONS, so `Module.symvers` has the vmlinux CRCs of this tree).
pub fn msm_tree(ctx: &Ctx, group: &GroupJob) -> Result<MsmTree> {
    let started = Instant::now();
    let home = ctx.env.home;

    let spec = &group.manifest.msm;
    let tree = external_of(group, &spec.external)?;
    let commit = &tree.commit;
    let src_rel = Path::new(MSM_CACHE).join("src").join(tree.key());
    let src = home.join(&src_rel)?;
    if !src.join("Makefile").is_file() {
        if src.exists() {
            home.remove_tree(&src_rel)?;
        }
        crate::infra::progress::step(
            crate::infra::progress::Verb::Staging,
            &format!("msm {commit} into {}", src.display()),
            |_| tree.export(&home.tmp_dir()?, &src),
        )?;
    }
    let constants = fs::read_to_string(src.join(CONSTANTS_FILE))
        .with_context(|| format!("cannot read {CONSTANTS_FILE} of the msm tree"))?;
    match constants_clang(&constants) {
        Some(version) if version == group.clang_version => {}
        Some(version) => bail!(
            "the msm tree asks for clang {version} but this build uses {}; the members must be built with the kernel's compiler",
            group.clang_version
        ),
        None => bail!("{CONSTANTS_FILE} of the msm tree has no CLANG_VERSION"),
    }

    // Configure in a scratch directory to learn the cache key.
    let scratch_rel = Path::new(MSM_CACHE).join(format!("configure-{}", std::process::id()));
    home.remove_tree(&scratch_rel)?;
    let scratch = home.create_dir_all(&scratch_rel)?;
    let mounts = ctx.mounts(&src, &scratch, None);
    let view = ctx.env.runner.view(&mounts)?;
    let make = |target: &[&str]| -> Vec<String> {
        let mut argv = ctx.make(&view, &view.out);
        argv.extend(target.iter().map(|t| t.to_string()));
        argv
    };
    crate::infra::progress::detail(&format!(
        "msm: configuring {} + {}",
        spec.defconfig,
        spec.fragments.join(" ")
    ));
    crate::infra::progress::step(
        crate::infra::progress::Verb::Compiling,
        &format!(
            "msm configuration {} + {}",
            spec.defconfig,
            spec.fragments.join(" ")
        ),
        |_| ctx.run(&mounts, "msm-defconfig", make(&[&spec.defconfig]), &[]),
    )?;
    if !spec.fragments.is_empty() {
        let mut merge = vec![
            "sh".to_string(),
            view.src.join(MERGE_CONFIG).display().to_string(),
            "-m".to_string(),
            "-O".to_string(),
            view.out.display().to_string(),
            view.out.join(".config").display().to_string(),
        ];
        merge.extend(
            spec.fragments
                .iter()
                .map(|f| view.src.join(f).display().to_string()),
        );
        ctx.run(&mounts, "msm-merge-config", merge, &[])?;
    }
    ctx.run(&mounts, "msm-olddefconfig", make(&["olddefconfig"]), &[])?;
    let config =
        fs::read_to_string(scratch.join(".config")).context("cannot read the msm .config")?;
    let mut args: Vec<String> = ctx
        .job
        .source
        .build
        .make_vars
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    args.push(format!("ARCH={}", ctx.job.source.arch));
    args.push(format!("ccache={}", ctx.job.ccache.is_some()));
    args.push("modules".to_string());
    let runner = (ctx.env.runner.kind(), ctx.env.runner.image_reference());
    let key = msm_key(&tree.key(), &group.clang_commit, runner, &args, &config);
    let key_rel = Path::new(MSM_CACHE).join(&key);
    let out = home.create_dir_all(key_rel.join("out"))?;
    let complete = home.join(key_rel.join(COMPLETE_MARKER))?;
    let cache_hit = complete.is_file();
    if cache_hit {
        crate::infra::progress::status(crate::infra::progress::Verb::Skipped, "msm build (cached)");
        crate::infra::progress::detail(&format!("msm cache {key} ({})", out.display()));
    } else {
        // An interrupted build is resumed incrementally in place.
        fs::copy(scratch.join(".config"), out.join(".config"))
            .context("cannot copy the msm .config")?;
        let mounts = ctx.mounts(&src, &out, None);
        let view = ctx.env.runner.view(&mounts)?;
        let mut argv = ctx.make(&view, &view.out);
        if ctx.job.ccache.is_some() {
            argv.push("CC=ccache clang".to_string());
        }
        let jobs = ctx.jobs.max(1);
        crate::infra::progress::detail(&format!(
            "msm: building {commit} (key {key}) with -j{jobs}; this takes a while the first time"
        ));
        let mut olddef = argv.clone();
        olddef.push("olddefconfig".to_string());
        ctx.run(&mounts, "msm-build-olddefconfig", olddef, &[])?;
        let mut build = argv.clone();
        build.push(format!("-j{jobs}"));
        build.push("modules".to_string());
        crate::infra::progress::step(
            crate::infra::progress::Verb::Compiling,
            &format!("msm {commit} with -j{jobs}"),
            |_| ctx.run(&mounts, "msm-build-modules", build, &[]),
        )?;
        let symvers = fs::read_to_string(out.join(MODULE_SYMVERS))
            .context("the msm build did not write Module.symvers")?;
        if !symvers
            .lines()
            .any(|l| l.split('\t').nth(2) == Some("vmlinux"))
        {
            crate::infra::progress::note(
                "msm: Module.symvers has no vmlinux CRCs; building vmlinux too",
            );
            let mut build = argv;
            build.push(format!("-j{jobs}"));
            build.extend(["vmlinux".to_string(), "modules".to_string()]);
            crate::infra::progress::step(
                crate::infra::progress::Verb::Compiling,
                "msm vmlinux and modules",
                |_| ctx.run(&mounts, "msm-build-vmlinux", build, &[]),
            )?;
            let symvers = fs::read_to_string(out.join(MODULE_SYMVERS))?;
            if !symvers
                .lines()
                .any(|l| l.split('\t').nth(2) == Some("vmlinux"))
            {
                bail!("the msm Module.symvers has no vmlinux CRCs even after building vmlinux");
            }
        }
        fs::write(&complete, format!("{commit}\n"))
            .context("cannot mark the msm build complete")?;
    }
    home.remove_tree(&scratch_rel)?;
    Ok(MsmTree {
        record: MsmRecord {
            commit: commit.clone(),
            key,
            cache_hit,
            seconds: started.elapsed().as_secs_f64(),
            out: out.display().to_string(),
            out_bytes: (!cache_hit).then(|| du(&out)),
        },
        src,
        out,
    })
}

/// The CRCs computed for the stock providers, by provider name; `complete`
/// providers (the hwid stub) must cover every stock export.
#[derive(Debug, Clone, Default)]
pub struct Computed {
    pub crcs: BTreeMap<String, BTreeMap<String, String>>,
    pub complete: BTreeSet<String>,
}

pub struct BuiltGroup {
    /// Member name and the unsigned, unstripped `.ko` that the build wrote,
    /// read once ([`crate::build::embed::capture`]), in build order.
    pub members: Vec<(String, Vec<u8>)>,
    pub computed: Computed,
}

/// Paths of one run of the group: host side and as the runner sees it.
struct Dirs {
    host: PathBuf,
    view: PathBuf,
}

impl Dirs {
    fn host(&self, rel: &str) -> PathBuf {
        self.host.join(rel)
    }
    fn view(&self, rel: &str) -> String {
        self.view.join(rel).display().to_string()
    }
}

/// Kernel Kconfig plus the package Kconfig on the msm `.config` plus the
/// package defconfig (`module_config` of ddk.py); returns the member's
/// configuration values and writes `.ddk/autoconf.h`.
#[expect(
    clippy::too_many_arguments,
    reason = "follows the inputs of module_config in ddk.py"
)]
fn module_config(
    ctx: &Ctx,
    mounts: &Mounts,
    view: &View,
    dirs: &Dirs,
    pkg: &str,
    package: &Package,
    msm_out: &Path,
    log: &str,
) -> Result<BTreeMap<String, String>> {
    let host_pkg = dirs.host(pkg);
    let ddk = host_pkg.join(".ddk");
    fs::create_dir_all(ddk.join("ext"))?;
    fs::create_dir_all(ddk.join("kcfg"))?;
    fs::write(
        ddk.join("ext/Kconfig.ext"),
        format!("source \"{}/{}\"\n", dirs.view(pkg), package.kconfig),
    )?;
    let kernel_config = fs::read_to_string(msm_out.join(".config"))?;
    let defconfig = fs::read_to_string(host_pkg.join(&package.defconfig))
        .with_context(|| format!("cannot read {}/{}", pkg, package.defconfig))?;
    fs::write(
        ddk.join("kcfg/.config"),
        format!("{kernel_config}{defconfig}"),
    )?;
    let kc_view = format!("{}/.ddk/kcfg", dirs.view(pkg));
    let mut argv = ctx.make(view, Path::new(&kc_view));
    argv.insert(1, "-s".to_string());
    argv.extend(["olddefconfig".to_string(), "syncconfig".to_string()]);
    ctx.run(
        mounts,
        log,
        argv,
        &[(
            "KCONFIG_EXT_PREFIX".to_string(),
            format!("{}/.ddk/ext/", dirs.view(pkg)),
        )],
    )?;
    let kernel = fs::read_to_string(msm_out.join("include/config/auto.conf"))?;
    let module = fs::read_to_string(ddk.join("kcfg/include/config/auto.conf"))?;
    let kernel_config = fs::read_to_string(msm_out.join(".config"))?;
    let changed = kernel_symbols_changed(&kernel, &kernel_config, &module);
    if !changed.is_empty() {
        bail!(
            "{pkg}: the module Kconfig changed kernel symbols: {}",
            changed.join(", ")
        );
    }
    let kernel_h = fs::read_to_string(msm_out.join("include/generated/autoconf.h"))?;
    let module_h = fs::read_to_string(ddk.join("kcfg/include/generated/autoconf.h"))?;
    fs::write(
        ddk.join("autoconf.h"),
        module_autoconf(&kernel_h, &module_h),
    )?;
    Ok(config_values(&module))
}

/// Builds every member in order, then the CRC sources of the stock
/// providers. `work` is an empty directory, created by lunar, for the
/// build directories; `stock` holds the stock providers' images by name
/// (from the first allowlisted module set). Each member is read once from
/// its package directory below `work`, without following a link.
pub fn build_members(
    ctx: &Ctx,
    group: &GroupJob,
    msm: &MsmTree,
    work: &Path,
    stock: &BTreeMap<String, Vec<u8>>,
) -> Result<BuiltGroup> {
    let manifest = &group.manifest;
    let tmp = ctx.env.home.tmp_dir()?;
    fs::create_dir_all(work)?;
    let mounts = ctx.mounts(&msm.src, &msm.out, Some(work));
    let view = ctx.env.runner.view(&mounts)?;
    let dirs = Dirs {
        host: work.to_path_buf(),
        view: view
            .modules
            .clone()
            .ok_or_else(|| anyhow!("the group directory is not mounted"))?,
    };
    // Headers of the group and the stock providers' exports.
    let include_prefix = format!("{INCLUDE_DIR}/");
    for (path, data) in &group.files {
        if let Some(rel) = path.strip_prefix(&include_prefix) {
            let target = dirs.host("hwid").join(rel);
            fs::create_dir_all(target.parent().unwrap_or(work))?;
            fs::write(&target, data)?;
        }
    }
    fs::create_dir_all(dirs.host("hwid"))?;
    fs::create_dir_all(dirs.host("stock"))?;
    let mut stock_files = Vec::new();
    for provider in &manifest.stock_providers {
        let data = stock
            .get(provider)
            .ok_or_else(|| anyhow!("stock provider {provider} is not in the module set"))?;
        let rel = format!("stock/{provider}.symvers");
        fs::write(dirs.host(&rel), stock_symvers(provider, data)?)?;
        stock_files.push(dirs.view(&rel));
    }
    let mut ext_dirs: BTreeMap<String, String> = BTreeMap::new();
    let mut export_ext = |id: &str| -> Result<String> {
        if let Some(found) = ext_dirs.get(id) {
            return Ok(found.clone());
        }
        let rel = format!("ext/{id}");
        external_of(group, id)?.export(&tmp, &dirs.host(&rel))?;
        ext_dirs.insert(id.to_string(), rel.clone());
        Ok(rel)
    };
    let kcflags = &manifest.msm.kcflags;

    let mut built: Vec<(String, Vec<u8>)> = Vec::new();
    let mut symvers_of: BTreeMap<String, String> = BTreeMap::new();
    for member in &manifest.members {
        let name = &member.name;
        crate::infra::progress::detail(&format!("module group {}: building {name}", manifest.id));
        let bdir = format!("build/{name}");
        for tree in member.trees(manifest) {
            group
                .trees
                .get(tree)
                .ok_or_else(|| anyhow!("tree {tree} of group {} was not prepared", manifest.id))?
                .export(&tmp, &dirs.host(&format!("{bdir}/{tree}")))?;
        }
        let pkg = format!("{bdir}/{}", member.tree);
        let package = match &member.bzl {
            Some(file) => {
                let text = fs::read_to_string(dirs.host(&format!("{pkg}/{file}")))
                    .with_context(|| format!("cannot read {file} of {}", member.tree))?;
                bzl_package(
                    &text,
                    &manifest.msm.target,
                    member.chipset.as_deref().unwrap_or(""),
                )
                .with_context(|| format!("member {name}: {file}"))?
            }
            None => platform_package(member, &manifest.msm.target)?,
        };
        let cfg = module_config(
            ctx,
            &mounts,
            &view,
            &dirs,
            &pkg,
            &package,
            &msm.out,
            &format!("modgroup-{name}-kconfig"),
        )?;
        let mut extra_inc = vec![
            dirs.view(&format!("{bdir}/platform/inc")),
            dirs.view("hwid"),
        ];
        for include in &member.extra_includes {
            let base = match (&include.tree, &include.external) {
                (Some(tree), _) => format!("{bdir}/{tree}"),
                (None, Some(id)) => export_ext(id)?,
                (None, None) => bail!("member {name}: extra_includes entry without a base"),
            };
            extra_inc.push(dirs.view(&format!("{base}/{}", include.path)));
        }
        if member.bzl.is_some() {
            let defines = grep_defines(&member.greps, &|file| {
                fs::read(msm.src.join(file))
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })?;
            fs::write(dirs.host(&format!("{pkg}/.ddk/grep_defines.h")), defines)?;
        }
        let objs = objects(&package, &cfg);
        fs::write(
            dirs.host(&format!("{pkg}/Kbuild")),
            kbuild(name, &package, &objs, &extra_inc),
        )?;
        let mut extra: Vec<String> = member
            .deps
            .iter()
            .map(|dep| symvers_of[dep].clone())
            .collect();
        extra.extend(stock_files.iter().cloned());
        let mut argv = ctx.make(&view, &view.out);
        argv.push(format!("M={}", dirs.view(&pkg)));
        argv.push(format!("-j{}", ctx.jobs.max(1)));
        if ctx.job.ccache.is_some() {
            argv.push("CC=ccache clang".to_string());
        }
        argv.push(format!("KCFLAGS={kcflags}"));
        argv.push(format!("KBUILD_EXTRA_SYMBOLS={}", extra.join(" ")));
        argv.push("modules".to_string());
        crate::infra::progress::step(
            crate::infra::progress::Verb::Compiling,
            &format!("module group {} {name}", manifest.id),
            |_| ctx.run(&mounts, &format!("modgroup-{name}"), argv, &[]),
        )?;
        // No hook runs between this read and the signing: these bytes are
        // the member lunar signs, records and hands to the facts.
        let product = crate::build::embed::capture(work, &format!("{pkg}/{name}.ko"))
            .with_context(|| format!("member {name} of module group {}", manifest.id))?;
        symvers_of.insert(name.clone(), dirs.view(&format!("{pkg}/{MODULE_SYMVERS}")));
        built.push((name.clone(), product));
    }

    let mut computed = Computed::default();
    // ipam: the dataipa objects with ipam's own flags (ipam_crc.py).
    crate::infra::progress::detail(&format!(
        "module group {}: computing the ipam CRCs",
        manifest.id
    ));
    let crc = &manifest.crc;
    let ipam = "crc/ipam";
    external_of(group, &crc.dataipa)?.export(&tmp, &dirs.host(ipam))?;
    let rmnet_rel = export_ext(&crc.rmnet)?;
    let rmnet_dir = Path::new(&crc.rmnet_header)
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    if !dirs
        .host(&format!("{rmnet_rel}/{}", crc.rmnet_header))
        .is_file()
    {
        bail!("{} does not exist in {}", crc.rmnet_header, crc.rmnet);
    }
    let conf = fs::read_to_string(dirs.host(&format!("{ipam}/{}", crc.dataipa_defconfig)))
        .with_context(|| format!("cannot read {} of {}", crc.dataipa_defconfig, crc.dataipa))?;
    fs::write(
        dirs.host(&format!("{ipam}/gki_defconfig.conf")),
        strip_export(&conf),
    )?;
    let ipam_view = dirs.view(ipam);
    let mut includes: Vec<String> = IPAM_INCLUDES.iter().map(|i| format!("{IPA}/{i}")).collect();
    includes.push("config".to_string());
    let mut package = Package {
        kconfig: crc.dataipa_kconfig.clone(),
        defconfig: "gki_defconfig.conf".to_string(),
        srcs: Vec::new(),
        cond: Vec::new(),
        includes,
        copts: vec![
            format!("-DGSI_TRACE_INCLUDE_PATH={ipam_view}/{IPA}/gsi"),
            format!("-DIPA_TRACE_INCLUDE_PATH={ipam_view}/{IPA}/ipa/ipa_v3"),
            format!("-DRNDIS_TRACE_INCLUDE_PATH={ipam_view}/{IPA}/ipa/ipa_clients"),
            "-DCONFIG_IPA_RMNET_MEM=y".to_string(),
        ],
    };
    let cfg = module_config(
        ctx,
        &mounts,
        &view,
        &dirs,
        ipam,
        &package,
        &msm.out,
        "modgroup-ipam-kconfig",
    )?;
    package.srcs = crc
        .ipam_objects
        .iter()
        .map(|o| format!("{}.c", o.trim_end_matches(".o")))
        .collect();
    let objs = objects(&package, &cfg);
    fs::write(
        dirs.host(&format!("{ipam}/Kbuild")),
        kbuild(
            "ipam",
            &package,
            &objs,
            &[dirs.view(&format!("{rmnet_rel}/{rmnet_dir}"))],
        ),
    )?;
    let mut argv = ctx.make(&view, &view.out);
    argv.push(format!("M={ipam_view}"));
    argv.push("KBUILD_SYMTYPES=1".to_string());
    argv.extend(crc.ipam_objects.iter().cloned());
    crate::infra::progress::step(
        crate::infra::progress::Verb::Compiling,
        &format!("module group {} ipam CRCs", manifest.id),
        |_| ctx.run(&mounts, "modgroup-crc-ipam", argv, &[]),
    )?;
    computed.crcs.insert(
        "ipam".to_string(),
        read_symvers_of(&dirs.host(ipam), &crc.ipam_objects)?,
    );

    // hwid: our header behind a stub exporting its functions.
    crate::infra::progress::detail(&format!(
        "module group {}: computing the hwid CRCs",
        manifest.id
    ));
    let hwid = "crc/hwid";
    fs::create_dir_all(dirs.host(hwid))?;
    let stub_name = Path::new(&crc.hwid_stub)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stub = group
        .files
        .get(&crc.hwid_stub)
        .ok_or_else(|| anyhow!("{} is not in the group directory", crc.hwid_stub))?;
    fs::write(dirs.host(&format!("{hwid}/{stub_name}")), stub)?;
    let object = format!("{}.o", stub_name.trim_end_matches(".c"));
    fs::write(
        dirs.host(&format!("{hwid}/Kbuild")),
        format!("obj-m := {object}\nccflags-y += -I{}\n", dirs.view("hwid")),
    )?;
    let mut argv = ctx.make(&view, &view.out);
    argv.push(format!("M={}", dirs.view(hwid)));
    argv.push(format!("KCFLAGS={kcflags}"));
    argv.push("KBUILD_SYMTYPES=1".to_string());
    argv.push(object.clone());
    crate::infra::progress::step(
        crate::infra::progress::Verb::Compiling,
        &format!("module group {} hwid CRCs", manifest.id),
        |_| ctx.run(&mounts, "modgroup-crc-hwid", argv, &[]),
    )?;
    computed.crcs.insert(
        "hwid".to_string(),
        read_symvers_of(&dirs.host(hwid), &[object])?,
    );
    computed.complete.insert("hwid".to_string());
    Ok(BuiltGroup {
        members: built,
        computed,
    })
}

fn read_symvers_of(dir: &Path, objects: &[String]) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for object in objects {
        let path = Path::new(object);
        let cmd = dir
            .join(path.parent().unwrap_or(Path::new("")))
            .join(format!(
                ".{}.cmd",
                path.file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default()
            ));
        let text =
            fs::read_to_string(&cmd).with_context(|| format!("cannot read {}", cmd.display()))?;
        all.extend(parse_symver_lines(&text));
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::modgroup::{GroupManifest, tests::SAMPLE};

    #[test]
    fn a_module_kconfig_must_not_change_kernel_symbols() {
        let kernel = "# c\nCONFIG_A=y\nCONFIG_B=m\nCONFIG_S=\"x\"\n";
        let added = "CONFIG_A=y\nCONFIG_B=m\nCONFIG_S=\"x\"\nCONFIG_CNSS2=m\n";
        let config = "CONFIG_A=y\n# CONFIG_OFF is not set\n# CONFIG_STR is not set\n";
        assert!(kernel_symbols_changed(kernel, config, added).is_empty());
        let changed = "CONFIG_A=y\nCONFIG_B=y\nCONFIG_CNSS2=m\n";
        assert_eq!(
            kernel_symbols_changed(kernel, config, changed),
            ["CONFIG_B", "CONFIG_S"]
        );
        // A symbol the kernel leaves unset may not be set by the member,
        // to y, m or a value.
        for set in ["CONFIG_OFF=y", "CONFIG_OFF=m", "CONFIG_STR=\"v\""] {
            let module = format!("{added}{set}\n");
            let symbol = set.split_once('=').unwrap().0;
            assert_eq!(
                kernel_symbols_changed(kernel, config, &module),
                [symbol],
                "{set}"
            );
        }
    }

    #[test]
    fn autoconf_keeps_only_added_defines() {
        let kernel = "#define CONFIG_A 1\n#define CONFIG_B_MODULE 1\n";
        let module = "#define CONFIG_A 1\n#define CONFIG_Z 1\n#define CONFIG_B_MODULE 1\n#define CONFIG_C 1\n#define X 1\n";
        assert_eq!(
            module_autoconf(kernel, module),
            "#define CONFIG_C 1\n#define CONFIG_Z 1\n"
        );
    }

    #[test]
    fn kbuild_matches_ddk_py() {
        let manifest = GroupManifest::parse(SAMPLE).unwrap();
        let package = platform_package(&manifest.members[1], "pineapple").unwrap();
        assert_eq!(package.kconfig, "b/Kconfig");
        assert_eq!(package.defconfig, "b/pineapple_gki_defconfig");
        assert_eq!(package.includes, ["a"]);
        let cfg: BTreeMap<String, String> = [("CONFIG_X".to_string(), "m".to_string())].into();
        let objs = objects(&package, &cfg);
        assert_eq!(objs, ["b/b.o", "b/x.o"]);
        assert_eq!(objects(&package, &BTreeMap::new()), ["b/b.o"]);
        let text = kbuild("b", &package, &objs, &["/m/inc".to_string()]);
        assert_eq!(
            text,
            "# generated by lunar (ddk)\nobj-m := b.o\nb-y := \\\n\tb/b.o \\\n\tb/x.o\nccflags-y += -I$(src)/a -I/m/inc\nccflags-y += -include $(src)/.ddk/autoconf.h \n"
        );
    }

    #[test]
    fn bzl_package_follows_cld_spec() {
        let text = r#"
_target_chipset_map = {"pineapple": ["peach", "kiwi-v2"]}
_chipset_hw_map = {"kiwi-v2": "BERYLLIUM"}
_chipset_header_map = {"kiwi-v2": ["api/hw/kiwi/v2", "cmn/hal/wifi3.0/kiwi"]}
_hw_header_map = {"BERYLLIUM": ["cmn/hal/wifi3.0/be"]}
_fixed_includes = ["configs/default_config.h", "configs/config_to_feature.h"]
_fixed_ipaths = ["api/fw"]
_fixed_srcs = ["a.c", "a.h", "b.c"]
_conditional_srcs = {
    "CONFIG_X": {True: ["x.c", "a.c"], False: ["nx.c"]},
    "CONFIG_Y": {True: ["y.c", "y.h"]},
}
"#;
        let package = bzl_package(text, "pineapple", "kiwi-v2").unwrap();
        assert_eq!(package.defconfig, "configs/pineapple_gki_kiwi-v2_defconfig");
        assert_eq!(
            package.includes,
            [
                "api/hw/kiwi/v2",
                "cmn/hal/wifi3.0/kiwi",
                "cmn/hal/wifi3.0/be",
                "api/fw",
                "."
            ]
        );
        assert_eq!(
            package.copts.join(" "),
            "-include $(src)/configs/default_config.h -include $(src)/configs/config_to_feature.h -Wunused-but-set-parameter -include $(src)/.ddk/grep_defines.h"
        );
        let cfg: BTreeMap<String, String> = [("CONFIG_X".to_string(), "y".to_string())].into();
        assert_eq!(objects(&package, &cfg), ["a.o", "b.o", "x.o"]);
        let cfg: BTreeMap<String, String> = [("CONFIG_Y".to_string(), "m".to_string())].into();
        assert_eq!(objects(&package, &cfg), ["a.o", "b.o", "nx.o", "y.o"]);
        assert!(bzl_package(text, "pineapple", "qca6490").is_err());
        let bad = text.replace(r#"["api/fw"]"#, r#"["api/fw"] + _extra"#);
        let err = bzl_package(&bad, "pineapple", "kiwi-v2")
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 7"), "{err}");
    }

    #[test]
    fn greps_and_symver_lines() {
        let greps = vec![
            crate::build::modgroup::Grep {
                pattern: "link_id".into(),
                file: "a.h".into(),
                flag: "HAS_A".into(),
            },
            crate::build::modgroup::Grep {
                pattern: "nothing".into(),
                file: "a.h".into(),
                flag: "HAS_B".into(),
            },
        ];
        let out = grep_defines(&greps, &|f| {
            (f == "a.h").then(|| "int link_id;".to_string())
        })
        .unwrap();
        assert_eq!(out, "#define HAS_A (1)\n");
        let cmd = "cmd_x := clang\n#SYMVER get_hw_id_value 0x89a009ef\n#SYMVER b 0x1\n";
        let parsed = parse_symver_lines(cmd);
        assert_eq!(parsed["get_hw_id_value"], "0x89a009ef");
        assert_eq!(parsed["b"], "0x00000001");
        assert_eq!(
            strip_export("export CONFIG_A=y\nCONFIG_B=m\n"),
            "CONFIG_A=y\nCONFIG_B=m\n"
        );
        assert_eq!(
            constants_clang("BRANCH=x\nCLANG_VERSION=r487747c\n").unwrap(),
            "r487747c"
        );
        let host = (RunnerKind::Host, "");
        let a = msm_key("c", "k", host, &["LLVM=1".into()], "CONFIG_A=y\n");
        assert_ne!(
            a,
            msm_key("c", "k", host, &["LLVM=1".into()], "CONFIG_A=m\n")
        );
        assert_eq!(a.len(), 16);
        let one = (RunnerKind::Container, "localhost/lunar:1");
        let two = (RunnerKind::Container, "localhost/lunar:2");
        let c1 = msm_key("c", "k", one, &["LLVM=1".into()], "CONFIG_A=y\n");
        let c2 = msm_key("c", "k", two, &["LLVM=1".into()], "CONFIG_A=y\n");
        assert_ne!(a, c1, "host and container trees are cached apart");
        assert_ne!(c1, c2, "each image has its own tree");
        let same_image = msm_key(
            "c",
            "k",
            (RunnerKind::Container, ""),
            &["LLVM=1".into()],
            "CONFIG_A=y\n",
        );
        assert_ne!(a, same_image, "the runner alone keys the tree");
    }
}
