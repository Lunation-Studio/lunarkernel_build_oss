// SPDX-License-Identifier: Apache-2.0
//! `--toolchain system`: build with the clang, rustc and bindgen of the host
//! instead of the prebuilts that `lunar.lock` pins.
//!
//! AOSP publishes the kernel toolchains for linux-x86 only. Its linux-arm64
//! clang and Rust prebuilts exist on other branches and in other versions
//! than any kernel branch pins, so an arm64 host (a phone chroot, an arm64
//! runner) builds with a toolchain it installed itself. The tools must have
//! the major versions of the pinned ones: the LLVM major of the pinned clang
//! (read from its `AndroidVersion.txt`) and the `1.N` release of the pinned
//! Rust.
//!
//! The tools found are linked into
//! `cache/toolchains/system/<hash>/<component>/bin`, one directory per
//! component that the source plans and the host can stand in for, so both
//! the runner and the build see the layout of the pinned prebuilts: PATH
//! holds only these links and hostbin, and `LIBCLANG_PATH` is the clang
//! component's `lib`. build-tools and kernel-build-tools become the host's
//! own make, m4, flex and pahole (hostbin already links them when the
//! components are absent), and host-sysroot is dropped: host programs use the
//! host libc, as in the container.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::lock::LockedToolchain;
use crate::infra::doctor::{CheckLevel, DoctorCheck};
use crate::infra::error::{ErrorDetails, ErrorExt, ResultExt};
use crate::infra::home::Home;
use crate::infra::remote::{Fetcher, GitRef};
use crate::infra::runner::{self, is_executable_file};
use crate::source::content;
use crate::source::toolchain::{self, ComponentPlan};

/// The file of an AOSP clang prebuilt whose first line is its LLVM version.
pub const ANDROID_VERSION_FILE: &str = "AndroidVersion.txt";
const SYSTEM_DIR: &str = "cache/toolchains/system";
const HASH_LENGTH: usize = 12;
/// A file of `RUST_LIB_SRC`, which the kernel takes from `rustc --print
/// sysroot` (rustup: the `rust-src` component).
const RUST_SRC_PROBE: &str = "lib/rustlib/src/rust/library/core/src/lib.rs";

/// Where the compilers of a build come from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// The prebuilts that `lunar.lock` pins.
    #[default]
    Lock,
    /// The host's own clang, rustc and bindgen (`--toolchain system`).
    System,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Lock => "lock",
            Origin::System => "system",
        }
    }
}

/// How a component of the source is replaced by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stand {
    /// LLVM programs next to the system clang, linked into `clang/bin`.
    Clang,
    /// bindgen, linked into `clang-tools/bin`.
    Bindgen,
    /// The rustc of `rustc --print sysroot`, linked into `<component>/bin`.
    Rust,
    /// Host programs that hostbin links; only checked here.
    Host(&'static [&'static str]),
    /// Left out (host-sysroot: host programs use the host libc).
    Dropped,
}

fn stand_in(component: &str) -> Option<Stand> {
    match component {
        "clang" => Some(Stand::Clang),
        "clang-tools" => Some(Stand::Bindgen),
        "rust" | "rust-toolchain" => Some(Stand::Rust),
        "build-tools" => Some(Stand::Host(&["make", "m4", "flex"])),
        "kernel-build-tools" => Some(Stand::Host(&["pahole"])),
        "host-sysroot" => Some(Stand::Dropped),
        _ => None,
    }
}

/// The LLVM programs a kernel build with `LLVM=1` and lunar's checks run,
/// and whether the build needs them.
const LLVM_PROGRAMS: &[(&str, bool)] = &[
    ("clang", true),
    ("ld.lld", true),
    ("llvm-ar", true),
    ("llvm-nm", true),
    ("llvm-objcopy", true),
    ("llvm-objdump", true),
    ("llvm-readelf", true),
    ("llvm-strip", true),
    ("llvm-dwarfdump", true),
    ("clang++", false),
    ("llvm-link", false),
    ("llvm-size", false),
    ("llvm-symbolizer", false),
];

/// A program of the system toolchain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SystemTool {
    pub name: String,
    /// The component of the source it stands in for.
    pub component: String,
    /// The program the link points at (for rustc: the one in its sysroot,
    /// not a rustup proxy, which would not find the user's toolchains under
    /// the runner's HOME).
    pub path: String,
    /// The version line of `--version` (for LLVM programs: `LLVM X.Y.Z`);
    /// empty for programs that print none.
    pub version: String,
    /// The size of the program, so that an upgrade in place that keeps the
    /// version banner still changes the toolchain hash.
    #[serde(skip)]
    pub bytes: u64,
}

/// A pinned component the system toolchain is checked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pinned {
    pub component: String,
    /// The pinned version (`r536225`, `1.82.0.p2`).
    pub version: String,
    /// The LLVM version of the pinned clang (`19.0.1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llvm: Option<String>,
}

/// `toolchain` in `build.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolchainRecord {
    pub origin: Origin,
    /// The programs a system toolchain build ran.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<SystemTool>,
    /// The host programs that stand in for prebuilt build tools (make, m4,
    /// flex, pahole); the runner links them from the host.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub host: Vec<SystemTool>,
    /// The pinned versions they were checked against.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<Pinned>,
}

impl ToolchainRecord {
    pub fn lock() -> Self {
        Self {
            origin: Origin::Lock,
            tools: Vec::new(),
            host: Vec::new(),
            pinned: Vec::new(),
        }
    }
}

/// The result of looking for a system toolchain for one source.
#[derive(Debug, Clone)]
pub struct SystemToolchain {
    pub tools: Vec<SystemTool>,
    /// The host stand-ins for prebuilt build tools; checked and recorded,
    /// not linked (the runner's host tool links provide them).
    pub host: Vec<SystemTool>,
    /// The directory with libclang next to the system clang, for bindgen.
    pub libclang: Option<PathBuf>,
    /// The libclang files there with their sizes, for the hash.
    libclang_files: Vec<(String, u64)>,
    pub pinned: Vec<Pinned>,
    /// One row per program and per version check, for `lunar runner check`
    /// and the error of a build.
    pub checks: Vec<DoctorCheck>,
    /// The components linked into the toolchain directory, in plan order.
    linked: Vec<String>,
}

/// The pinned versions a system toolchain must match.
#[derive(Debug, Clone, Default)]
pub struct Expected {
    /// The pinned clang and its LLVM version, or why that is unknown.
    pub clang: Option<(LockedToolchain, Result<String, String>)>,
}

/// Where to look for programs: `search` (PATH order) for the toolchain,
/// `host` (the host runner's order) for the programs hostbin links.
pub struct Search<'a> {
    pub system: &'a [PathBuf],
    pub host: &'a [PathBuf],
}

/// The PATH directories in order, then the standard ones the host runner
/// also searches, so a toolchain put first in PATH wins.
pub fn system_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    for dir in runner::host_search_dirs() {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The LLVM version of the pinned clang: the first line of its
/// `AndroidVersion.txt`, from the installed prebuilt, an earlier lookup
/// cached in LUNAR_HOME, or the file at the pinned commit.
pub fn pinned_llvm(home: &Home, fetcher: &dyn Fetcher, clang: &LockedToolchain) -> Result<String> {
    let installed = home
        .join(toolchain::toolchain_dir(
            &clang.component,
            &clang.commit,
            &clang.subdir,
        ))?
        .join(ANDROID_VERSION_FILE);
    let cached = Path::new(SYSTEM_DIR).join("pinned").join(format!(
        "{}.txt",
        toolchain::dir_name(&clang.commit, &clang.subdir)
    ));
    let text = if installed.is_file() {
        fs::read_to_string(&installed)
            .with_context(|| format!("cannot read {}", installed.display()))?
    } else if home.join(&cached)?.is_file() {
        let path = home.join(&cached)?;
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?
    } else {
        let path = format!("{}/{ANDROID_VERSION_FILE}", clang.subdir.trim_matches('/'));
        let text = fetcher
            .fetch(&clang.repo, &GitRef::Commit(clang.commit.clone()), &path)
            .map_err(anyhow::Error::new)
            .with_context(|| {
                format!(
                    "cannot read {path} of the pinned clang {} at {}",
                    clang.version, clang.commit
                )
            })
            .coded(
                ErrorDetails::new("toolchain.pinned_version_unknown")
                    .hint("--toolchain system checks the system clang against the LLVM version of the pinned clang; let lunar reach the prebuilts repository once, or fetch the pinned clang")
                    .next("lunar toolchain fetch"),
            )?;
        if parse_version_line(&text).is_some() {
            // Write beside it and rename, so a concurrent lookup never
            // reads a partial file.
            let stage = cached.with_extension(format!("txt.{}", std::process::id()));
            let staged = home.write(&stage, &text)?;
            let path = home.join(&cached)?;
            fs::rename(&staged, &path)
                .with_context(|| format!("cannot write {}", path.display()))?;
        }
        text
    };
    parse_version_line(&text).ok_or_else(|| {
        anyhow::anyhow!(
            "{ANDROID_VERSION_FILE} of the pinned clang {} does not start with an LLVM version",
            clang.version
        )
    })
}

/// The leading `X.Y.Z` of the first line.
fn parse_version_line(text: &str) -> Option<String> {
    let first = text.lines().next()?.trim();
    leading_version(first).map(str::to_string)
}

/// The run of digits and dots at the start of `text`, if it starts with a
/// number.
fn leading_version(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let version = text[..end].trim_end_matches('.');
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then_some(version)
}

/// The version after `clang version ` in `clang --version`, as in
/// `Debian clang version 19.1.7 (3)` or `Android (…) clang version 19.0.1`.
pub fn clang_version(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("clang version ")?;
    leading_version(rest)
}

/// The version of `rustc 1.82.0 (f6e511eec 2024-10-15)`.
pub fn rustc_version(line: &str) -> Option<&str> {
    leading_version(line.strip_prefix("rustc ")?)
}

/// The LLVM version in the `--version` output of an LLVM program:
/// `LLVM version 19.0.1` (llvm-ar, llvm-nm, ...), `LLD 19.0.1` (ld.lld) or
/// `clang version 19.0.1` (clang++), with or without a vendor prefix.
pub fn llvm_version(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        ["LLVM version ", "LLD ", "clang version "]
            .iter()
            .find_map(|marker| leading_version(line.split_once(marker)?.1))
    })
}

/// The version of `bindgen 0.69.5`.
pub fn bindgen_version(line: &str) -> Option<&str> {
    leading_version(line.strip_prefix("bindgen ")?)
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// `1.82` of `1.82.0.p2`: the Rust release, which carries the language and
/// library changes (the major is always 1).
fn rust_release(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn first_line(program: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(stdout.lines().next().unwrap_or("").trim().to_string())
}

/// The whole standard output of a program that exits successfully.
fn output_text(program: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The size of the file a path resolves to; 0 when it cannot be read.
fn size_of(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

fn find(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|path| is_executable_file(path))
}

fn row(name: impl Into<String>, status: CheckLevel, detail: String) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        status,
        detail,
        hint: None,
    }
}

fn hinted(mut check: DoctorCheck, hint: impl Into<String>) -> DoctorCheck {
    if check.status != CheckLevel::Ok {
        check.hint = Some(hint.into());
    }
    check
}

/// Looks for the system programs that stand in for `plans` and checks their
/// versions against the pinned ones.
pub fn probe(plans: &[ComponentPlan], expected: &Expected, search: &Search) -> SystemToolchain {
    let mut found = SystemToolchain {
        tools: Vec::new(),
        host: Vec::new(),
        libclang: None,
        libclang_files: Vec::new(),
        pinned: Vec::new(),
        checks: Vec::new(),
        linked: Vec::new(),
    };
    let rust_planned = plans
        .iter()
        .any(|p| stand_in(&p.component) == Some(Stand::Rust));
    for plan in plans {
        match stand_in(&plan.component) {
            Some(Stand::Clang) => found.probe_clang(plan, expected, search, rust_planned),
            Some(Stand::Bindgen) => found.probe_bindgen(plan, search, rust_planned),
            Some(Stand::Rust) => found.probe_rust(plan, search),
            Some(Stand::Host(programs)) => {
                for name in programs {
                    found.probe_host(plan, search, name);
                }
            }
            Some(Stand::Dropped) => {}
            None => found.checks.push(hinted(
                row(
                    format!("system {}", plan.component),
                    CheckLevel::Fail,
                    "no system replacement for this toolchain component".to_string(),
                ),
                "build this source with the pinned toolchain (--toolchain lock)",
            )),
        }
    }
    found
}

impl SystemToolchain {
    fn add(&mut self, component: &str, name: &str, path: &Path, version: &str) {
        self.tools.push(SystemTool {
            name: name.to_string(),
            component: component.to_string(),
            path: path.display().to_string(),
            version: version.to_string(),
            bytes: size_of(path),
        });
        if !self.linked.iter().any(|c| c == component) {
            self.linked.push(component.to_string());
        }
    }

    fn probe_clang(
        &mut self,
        plan: &ComponentPlan,
        expected: &Expected,
        search: &Search,
        rust_planned: bool,
    ) {
        let Some(clang) = find(search.system, "clang") else {
            self.checks.push(hinted(
                row(
                    "system clang",
                    CheckLevel::Fail,
                    "not found in PATH".to_string(),
                ),
                "install clang and put its bin directory first in PATH (Debian: PATH=/usr/lib/llvm-<N>/bin:$PATH)",
            ));
            return;
        };
        // The LLVM programs of the same installation: next to the real clang
        // (/usr/lib/llvm-19/bin for /usr/bin/clang on Debian), then next to
        // the clang in PATH, then anywhere in PATH.
        let real = fs::canonicalize(&clang).unwrap_or_else(|_| clang.clone());
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in [real.parent(), clang.parent()].into_iter().flatten() {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
        dirs.extend(search.system.iter().cloned());
        let line = first_line(&clang, &["--version"]).unwrap_or_default();
        let version = clang_version(&line).map(str::to_string);
        match &expected.clang {
            Some((pinned, llvm)) => {
                self.pinned.push(Pinned {
                    component: plan.component.clone(),
                    version: pinned.version.clone(),
                    llvm: llvm.as_ref().ok().cloned(),
                });
                let check = match (llvm, version.as_deref()) {
                    (Err(why), _) => row(
                        "system clang version",
                        CheckLevel::Fail,
                        format!("cannot read the LLVM version of the pinned clang: {why}"),
                    ),
                    (Ok(_), None) => row(
                        "system clang version",
                        CheckLevel::Fail,
                        format!("cannot read the version of {}: {line:?}", clang.display()),
                    ),
                    (Ok(want), Some(have)) if major(want) == major(have) => row(
                        "system clang version",
                        CheckLevel::Ok,
                        format!(
                            "LLVM {have}, the major of the pinned clang {} (LLVM {want})",
                            pinned.version
                        ),
                    ),
                    (Ok(want), Some(have)) => hinted(
                        row(
                            "system clang version",
                            CheckLevel::Fail,
                            format!(
                                "LLVM {have}, but the pinned clang {} is LLVM {want}",
                                pinned.version
                            ),
                        ),
                        format!(
                            "install LLVM {} and put its bin directory first in PATH",
                            major(want).map_or_else(|| want.clone(), |m| m.to_string())
                        ),
                    ),
                };
                self.checks.push(check);
            }
            None => self.checks.push(row(
                "system clang version",
                CheckLevel::Fail,
                "lunar.lock pins no clang for this source to compare with".to_string(),
            )),
        }
        let clang_major = version.as_deref().and_then(major);
        for (name, required) in LLVM_PROGRAMS {
            let path = if *name == "clang" {
                Some(clang.clone())
            } else {
                find(&dirs, name)
            };
            let Some(path) = path else {
                if *required {
                    self.checks.push(hinted(
                        row(
                            format!("system {name}"),
                            CheckLevel::Fail,
                            format!("not found next to {} or in PATH", real.display()),
                        ),
                        "install the LLVM tools of the same version as clang (Debian: llvm-<N> and lld-<N>)",
                    ));
                }
                continue;
            };
            // Every LLVM program must come from clang's major version: an
            // ld.lld or llvm-objcopy of another release found further down
            // PATH links or rewrites objects differently.
            let tool_version = if *name == "clang" {
                version.clone()
            } else {
                output_text(&path, &["--version"])
                    .as_deref()
                    .and_then(llvm_version)
                    .map(str::to_string)
            };
            let problem = match (&tool_version, clang_major) {
                (_, None) if *name == "clang" => None,
                (None, _) => Some(format!(
                    "{}: cannot read its LLVM version from --version",
                    path.display()
                )),
                (Some(have), Some(want)) if major(have) != Some(want) => Some(format!(
                    "{}: LLVM {have}, but clang is LLVM {want}",
                    path.display()
                )),
                _ => None,
            };
            let failed = problem.is_some();
            if let Some(problem) = problem {
                self.checks.push(hinted(
                    row(
                        format!("system {name}"),
                        if *required {
                            CheckLevel::Fail
                        } else {
                            CheckLevel::Warn
                        },
                        if *required {
                            problem
                        } else {
                            format!("{problem}; not linked")
                        },
                    ),
                    "put the bin directory of clang's own LLVM installation first in PATH (Debian: /usr/lib/llvm-<N>/bin), or install its llvm-<N> and lld-<N>",
                ));
                if !*required {
                    continue;
                }
            }
            let recorded = if *name == "clang" {
                line.clone()
            } else {
                tool_version
                    .as_deref()
                    .map(|v| format!("LLVM {v}"))
                    .unwrap_or_default()
            };
            self.add(&plan.component, name, &path, &recorded);
            // AOSP's clang and clang++ are compiler wrappers that run
            // `<their directory>/<name>.real`; link that too, so a
            // linux-arm64 AOSP prebuilt in PATH works through the links.
            let canonical = fs::canonicalize(&path).ok();
            let wrapped = [path.parent(), canonical.as_deref().and_then(Path::parent)]
                .into_iter()
                .flatten()
                .map(|dir| dir.join(format!("{name}.real")))
                .find(|real| is_executable_file(real));
            if let Some(wrapped) = &wrapped {
                self.add(&plan.component, &format!("{name}.real"), wrapped, &recorded);
            }
            if failed {
                continue;
            }
            let mut detail = if recorded.is_empty() {
                path.display().to_string()
            } else {
                format!("{}: {recorded}", path.display())
            };
            if wrapped.is_some() {
                detail.push_str(&format!(" (a wrapper; {name}.real is linked too)"));
            }
            self.checks
                .push(row(format!("system {name}"), CheckLevel::Ok, detail));
        }
        let lib = real.parent().and_then(Path::parent).map(|p| p.join("lib"));
        let files = lib.as_deref().map(libclang_files).unwrap_or_default();
        match lib.filter(|_| !files.is_empty()) {
            Some(dir) => {
                self.checks.push(row(
                    "system libclang",
                    CheckLevel::Ok,
                    format!(
                        "{} ({})",
                        dir.display(),
                        files
                            .iter()
                            .map(|(name, _)| name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
                self.libclang = Some(dir);
                self.libclang_files = files;
            }
            None => self.checks.push(hinted(
                row(
                    "system libclang",
                    if rust_planned {
                        CheckLevel::Fail
                    } else {
                        CheckLevel::Ok
                    },
                    format!(
                        "no libclang in the lib directory next to {}{}",
                        real.display(),
                        if rust_planned {
                            "; bindgen needs it"
                        } else {
                            " (not needed without Rust)"
                        }
                    ),
                ),
                "install libclang of the same version as clang (Debian: libclang1-<N>)",
            )),
        }
    }

    fn probe_bindgen(&mut self, plan: &ComponentPlan, search: &Search, rust_planned: bool) {
        match find(search.system, "bindgen") {
            Some(path) => {
                let line = first_line(&path, &["--version"]).unwrap_or_default();
                if bindgen_version(&line).is_none() {
                    self.checks.push(hinted(
                        row(
                            "system bindgen",
                            if rust_planned {
                                CheckLevel::Fail
                            } else {
                                CheckLevel::Warn
                            },
                            format!(
                                "{}: cannot read its version from --version ({line:?}); not linked",
                                path.display()
                            ),
                        ),
                        "install a working bindgen (cargo install --locked bindgen-cli) and put it in PATH",
                    ));
                    return;
                }
                self.add(&plan.component, "bindgen", &path, &line);
                self.checks.push(row(
                    "system bindgen",
                    CheckLevel::Ok,
                    format!("{}: {line}", path.display()),
                ));
            }
            None => self.checks.push(hinted(
                row(
                    "system bindgen",
                    if rust_planned {
                        CheckLevel::Fail
                    } else {
                        CheckLevel::Ok
                    },
                    if rust_planned {
                        "not found in PATH; the kernel's Rust support needs it".to_string()
                    } else {
                        "not found in PATH (not needed without Rust)".to_string()
                    },
                ),
                "install bindgen (cargo install --locked bindgen-cli) and put it in PATH",
            )),
        }
    }

    /// A host program that stands in for a prebuilt build tool: it must run
    /// `--version`, whose first line is recorded.
    fn probe_host(&mut self, plan: &ComponentPlan, search: &Search, name: &str) {
        let Some(path) = find(search.host, name) else {
            self.checks.push(hinted(
                row(
                    format!("system {name}"),
                    CheckLevel::Fail,
                    format!("not found on the host; it stands in for {}", plan.component),
                ),
                format!("install {name} on the host"),
            ));
            return;
        };
        let Some(line) = first_line(&path, &["--version"]) else {
            self.checks.push(hinted(
                row(
                    format!("system {name}"),
                    CheckLevel::Fail,
                    format!(
                        "{}: `{name} --version` fails; it stands in for {}",
                        path.display(),
                        plan.component
                    ),
                ),
                format!("install a working {name} on the host"),
            ));
            return;
        };
        self.checks.push(row(
            format!("system {name}"),
            CheckLevel::Ok,
            format!(
                "{}: {line} (host tool, stands in for {})",
                path.display(),
                plan.component
            ),
        ));
        self.host.push(SystemTool {
            name: name.to_string(),
            component: plan.component.clone(),
            path: path.display().to_string(),
            version: line,
            bytes: size_of(&path),
        });
    }

    fn probe_rust(&mut self, plan: &ComponentPlan, search: &Search) {
        self.pinned.push(Pinned {
            component: plan.component.clone(),
            version: plan.version.clone(),
            llvm: None,
        });
        let Some(proxy) = find(search.system, "rustc") else {
            self.checks.push(hinted(
                row(
                    "system rustc",
                    CheckLevel::Fail,
                    "not found in PATH".to_string(),
                ),
                format!(
                    "install Rust {} with rust-src (rustup toolchain install {} --component rust-src)",
                    release_text(&plan.version),
                    rustup_name(&plan.version)
                ),
            ));
            return;
        };
        // Link the rustc of the sysroot: a rustup proxy picks the toolchain
        // from HOME and RUSTUP_TOOLCHAIN, which the runner replaces.
        let sysroot = first_line(&proxy, &["--print", "sysroot"])
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let rustc = sysroot
            .as_ref()
            .map(|s| s.join("bin/rustc"))
            .filter(|p| is_executable_file(p))
            .unwrap_or_else(|| proxy.clone());
        let line = first_line(&rustc, &["--version"]).unwrap_or_default();
        let have = rustc_version(&line);
        let check = match (rust_release(&plan.version), have.and_then(rust_release)) {
            (Some(want), Some(got)) if want == got => row(
                "system rustc version",
                CheckLevel::Ok,
                format!(
                    "{}, the release of the pinned Rust {}",
                    have.unwrap_or_default(),
                    plan.version
                ),
            ),
            (Some(_), Some(_)) => row(
                "system rustc version",
                CheckLevel::Fail,
                format!(
                    "{}, but the pinned Rust is {}",
                    have.unwrap_or_default(),
                    plan.version
                ),
            ),
            (None, _) => row(
                "system rustc version",
                CheckLevel::Fail,
                format!("cannot read the pinned Rust version {:?}", plan.version),
            ),
            (_, None) => row(
                "system rustc version",
                CheckLevel::Fail,
                format!("cannot read the version of {}: {line:?}", rustc.display()),
            ),
        };
        self.checks.push(hinted(
            check,
            format!(
                "install Rust {} (rustup toolchain install {} --component rust-src) and select it with RUSTUP_TOOLCHAIN or rustup default",
                release_text(&plan.version),
                rustup_name(&plan.version)
            ),
        ));
        self.add(&plan.component, "rustc", &rustc, &line);
        self.checks.push(row(
            "system rustc",
            CheckLevel::Ok,
            format!("{}: {line}", rustc.display()),
        ));
        let rust_src = sysroot.as_ref().map(|s| s.join(RUST_SRC_PROBE));
        self.checks.push(match rust_src {
            Some(probe) if probe.is_file() => row(
                "system rust-src",
                CheckLevel::Ok,
                sysroot
                    .as_ref()
                    .map(|s| s.join("lib/rustlib/src/rust/library").display().to_string())
                    .unwrap_or_default(),
            ),
            _ => hinted(
                row(
                    "system rust-src",
                    CheckLevel::Fail,
                    format!(
                        "no Rust library source in the sysroot of {}; the kernel needs it",
                        rustc.display()
                    ),
                ),
                "add the rust-src component (rustup component add rust-src)",
            ),
        });
        if let Some(rustfmt) = sysroot
            .as_ref()
            .map(|s| s.join("bin/rustfmt"))
            .filter(|p| is_executable_file(p))
        {
            self.add(&plan.component, "rustfmt", &rustfmt, "");
        }
    }

    /// The checks that fail.
    pub fn failures(&self) -> Vec<&DoctorCheck> {
        self.checks
            .iter()
            .filter(|c| c.status == CheckLevel::Fail)
            .collect()
    }

    /// Fails with `toolchain.system_unusable` unless every check passed.
    pub fn require(&self, source: &str) -> Result<()> {
        let failures = self.failures();
        if failures.is_empty() {
            return Ok(());
        }
        let lines: Vec<String> = failures
            .iter()
            .map(|c| match &c.hint {
                Some(hint) => format!("{}: {} ({hint})", c.name, c.detail),
                None => format!("{}: {}", c.name, c.detail),
            })
            .collect();
        Err(anyhow::anyhow!(
            "the system toolchain cannot build {source}:\n  {}",
            lines.join("\n  ")
        )
        .coded(
            ErrorDetails::new("toolchain.system_unusable")
                .hint("install the missing programs or the pinned major versions, or build with the pinned prebuilts (--toolchain lock)")
                .next(format!("lunar runner check --source {source} --runner host --toolchain system")),
        ))
    }

    /// The cache key of the toolchain: every program and host stand-in,
    /// where it points, its version and size, and the libclang files.
    /// Baselines and ccache keyed by it are rebuilt when the system
    /// toolchain changes, also by an upgrade in place.
    pub fn hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"system\n");
        for tool in &self.tools {
            for field in [&tool.component, &tool.name, &tool.path, &tool.version] {
                hasher.update(field.as_bytes());
                hasher.update(*b"\t");
            }
            hasher.update(tool.bytes.to_le_bytes());
            hasher.update(b"\n");
        }
        for tool in &self.host {
            for field in [&tool.component, &tool.name, &tool.path, &tool.version] {
                hasher.update(field.as_bytes());
                hasher.update(*b"\t");
            }
            hasher.update(tool.bytes.to_le_bytes());
            hasher.update(b"\n");
        }
        if let Some(lib) = &self.libclang {
            hasher.update(lib.as_os_str().as_encoded_bytes());
            for (name, bytes) in &self.libclang_files {
                hasher.update(name.as_bytes());
                hasher.update(bytes.to_le_bytes());
            }
        }
        content::hex(&hasher.finalize())[..HASH_LENGTH].to_string()
    }

    /// Writes the links into `cache/toolchains/system/<hash>/` and returns
    /// the component directories for the runner mounts, in plan order.
    pub fn materialize(&self, home: &Home) -> Result<Vec<(String, PathBuf)>> {
        let hash = self.hash();
        let relative = Path::new(SYSTEM_DIR).join(&hash);
        let target = home.join(&relative)?;
        if !target.is_dir() {
            let stage_relative =
                Path::new(SYSTEM_DIR).join(format!(".{hash}.{}", std::process::id()));
            home.remove_tree(&stage_relative)?;
            let stage = home.create_dir_all(&stage_relative)?;
            for component in &self.linked {
                let bin = stage.join(component).join("bin");
                fs::create_dir_all(&bin)
                    .with_context(|| format!("cannot create {}", bin.display()))?;
                for tool in self.tools.iter().filter(|t| &t.component == component) {
                    symlink(&tool.path, bin.join(&tool.name)).with_context(|| {
                        format!("cannot link {} in {}", tool.name, bin.display())
                    })?;
                }
                if component == "clang"
                    && let Some(lib) = &self.libclang
                {
                    symlink(lib, stage.join(component).join("lib")).with_context(|| {
                        format!("cannot link lib in {}", stage.join(component).display())
                    })?;
                }
            }
            if let Err(err) = fs::rename(&stage, &target) {
                let _ = fs::remove_dir_all(&stage);
                if !target.is_dir() {
                    return Err(err).with_context(|| format!("cannot create {}", target.display()));
                }
            }
        }
        Ok(self
            .linked
            .iter()
            .map(|component| (component.clone(), target.join(component)))
            .collect())
    }

    pub fn record(&self) -> ToolchainRecord {
        ToolchainRecord {
            origin: Origin::System,
            tools: self.tools.clone(),
            host: self.host.clone(),
            pinned: self.pinned.clone(),
        }
    }
}

/// The libclang shared libraries in `dir` (files, or links to files) with
/// their sizes, by name.
fn libclang_files(dir: &Path) -> Vec<(String, u64)> {
    let mut files: Vec<(String, u64)> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let meta = fs::metadata(entry.path()).ok()?;
                    (name.starts_with("libclang") && name.contains(".so") && meta.is_file())
                        .then_some((name, meta.len()))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn release_text(version: &str) -> String {
    rust_release(version).map_or_else(|| version.to_string(), |(a, b)| format!("{a}.{b}"))
}

/// `1.82.0` of `1.82.0.p2`, the name rustup installs.
fn rustup_name(version: &str) -> String {
    version.split('.').take(3).collect::<Vec<_>>().join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use crate::infra::error::FetchError;
    use crate::infra::remote::TreeEntry;

    fn plan(component: &str, version: &str) -> ComponentPlan {
        ComponentPlan {
            component: component.to_string(),
            version: version.to_string(),
            repo: format!("https://android.googlesource.com/{component}"),
            reference: "main-kernel-2025".to_string(),
            subdir: if component == "clang" {
                format!("clang-{version}")
            } else {
                "linux-x86".to_string()
            },
        }
    }

    fn pinned_clang() -> LockedToolchain {
        LockedToolchain {
            component: "clang".to_string(),
            version: "r536225".to_string(),
            repo: "https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86"
                .to_string(),
            reference: "main-kernel-2025".to_string(),
            commit: "77c95e8253c2c82ffd4fee92c0ad9f5ac1e8ca04".to_string(),
            subdir: "clang-r536225".to_string(),
            content_sha256: "0".repeat(64),
        }
    }

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "lunar-system-toolchain-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let dir = self.root.join(relative);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A program that prints `stdout` for any arguments.
        fn program(&self, relative: &str, script: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// An LLVM installation in `llvm/bin` with every program, clang
        /// reporting `version`, and libclang in `llvm/lib`; `bin/clang`
        /// links to it as on Debian.
        fn llvm(&self, version: &str) -> PathBuf {
            for (name, _) in LLVM_PROGRAMS {
                self.program(
                    &format!("llvm/bin/{name}"),
                    &format!("echo 'Debian clang version {version} (3)'"),
                );
            }
            fs::write(self.dir("llvm/lib").join("libclang.so.1"), b"").unwrap();
            let bin = self.dir("bin");
            symlink(self.root.join("llvm/bin/clang"), bin.join("clang")).unwrap();
            bin
        }

        /// rustc behind a rustup-like proxy: `bin/rustc` prints the sysroot,
        /// the sysroot's rustc prints `version`.
        fn rust(&self, version: &str, rust_src: bool) -> PathBuf {
            let sysroot = self.dir("rust-sysroot");
            self.program(
                "rust-sysroot/bin/rustc",
                &format!("echo 'rustc {version} (f6e511eec 2024-10-15)'"),
            );
            self.program("rust-sysroot/bin/rustfmt", "echo 'rustfmt 1.8.0'");
            if rust_src {
                let src = sysroot.join(RUST_SRC_PROBE);
                fs::create_dir_all(src.parent().unwrap()).unwrap();
                fs::write(src, b"").unwrap();
            }
            self.program(
                "cargo/rustc",
                &format!(
                    "if [ \"$1\" = --print ]; then echo {}; else echo 'rustc proxy'; fi",
                    sysroot.display()
                ),
            );
            self.program("cargo/bindgen", "echo 'bindgen 0.69.4'");
            self.root.join("cargo")
        }

        fn host(&self) -> PathBuf {
            for name in ["make", "m4", "flex", "pahole"] {
                self.program(&format!("host/{name}"), &format!("echo '{name}'"));
            }
            self.root.join("host")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn gki_612() -> Vec<ComponentPlan> {
        vec![
            plan("clang", "r536225"),
            plan("clang-tools", ""),
            plan("rust", "1.82.0.p2"),
            plan("build-tools", ""),
            plan("kernel-build-tools", ""),
            plan("host-sysroot", ""),
        ]
    }

    fn expected(llvm: &str) -> Expected {
        Expected {
            clang: Some((pinned_clang(), Ok(llvm.to_string()))),
        }
    }

    fn failing(found: &SystemToolchain) -> Vec<String> {
        found.failures().iter().map(|c| c.name.clone()).collect()
    }

    #[test]
    fn versions_parse_from_the_first_lines() {
        assert_eq!(
            clang_version("Debian clang version 19.1.7 (3)"),
            Some("19.1.7")
        );
        assert_eq!(
            clang_version(
                "Android (12285214, +pgo, +bolt, +lto, +mlgo, based on r536225) clang version 19.0.1 (https://android.googlesource.com/toolchain/llvm-project b3a530ec6537146650e42be89f1089e9a3588460)"
            ),
            Some("19.0.1")
        );
        assert_eq!(clang_version("clang version 22.0.1git"), Some("22.0.1"));
        assert_eq!(clang_version("GNU Make 4.3"), None);
        assert_eq!(
            rustc_version("rustc 1.82.0 (f6e511eec 2024-10-15)"),
            Some("1.82.0")
        );
        assert_eq!(
            rustc_version("rustc 1.83.0-nightly (abc 2024-09-01)"),
            Some("1.83.0")
        );
        assert_eq!(rust_release("1.82.0.p2"), Some((1, 82)));
        assert_eq!(rust_release("1.91.1.p3"), Some((1, 91)));
        assert_eq!(rustup_name("1.82.0.p2"), "1.82.0");
        assert_eq!(
            parse_version_line("19.0.1\nbased on r536225\n").as_deref(),
            Some("19.0.1")
        );
        assert_eq!(parse_version_line("based on r536225\n"), None);
        assert_eq!(
            llvm_version("LLD 19.0.1 (compatible with GNU linkers)"),
            Some("19.0.1")
        );
        assert_eq!(
            llvm_version("Ubuntu LLD 18.1.3 (compatible with GNU linkers)"),
            Some("18.1.3")
        );
        assert_eq!(
            llvm_version(
                "llvm-nm, compatible with GNU nm\nLLVM (http://llvm.org/):\n  LLVM version 19.0.1\n  Optimized build.\n"
            ),
            Some("19.0.1")
        );
        assert_eq!(
            llvm_version("Homebrew LLVM version 19.1.7\n  Optimized build.\n"),
            Some("19.1.7")
        );
        assert_eq!(
            llvm_version("Debian clang version 19.1.7 (3)\nTarget: aarch64-unknown-linux-gnu\n"),
            Some("19.1.7")
        );
        assert_eq!(llvm_version("GNU ld (GNU Binutils) 2.42"), None);
        assert_eq!(bindgen_version("bindgen 0.69.5"), Some("0.69.5"));
        assert_eq!(bindgen_version("error: unknown flag"), None);
    }

    #[test]
    fn a_complete_system_toolchain_passes_and_links_each_component() {
        let fx = Fixture::new("complete");
        let bin = fx.llvm("19.1.7");
        let cargo = fx.rust("1.82.0", true);
        let host = fx.host();
        let system = vec![bin, cargo];
        let found = probe(
            &gki_612(),
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert!(found.failures().is_empty(), "{:#?}", found.checks);
        assert_eq!(found.linked, ["clang", "clang-tools", "rust"]);
        let rustc = found.tools.iter().find(|t| t.name == "rustc").unwrap();
        assert!(
            rustc.path.ends_with("rust-sysroot/bin/rustc"),
            "the sysroot's rustc, not the proxy: {}",
            rustc.path
        );
        assert_eq!(rustc.version, "rustc 1.82.0 (f6e511eec 2024-10-15)");
        let lld = found.tools.iter().find(|t| t.name == "ld.lld").unwrap();
        assert!(
            lld.path.ends_with("llvm/bin/ld.lld"),
            "next to the real clang: {}",
            lld.path
        );
        assert_eq!(found.libclang, Some(fx.root.join("llvm/lib")));
        assert_eq!(
            found.pinned,
            [
                Pinned {
                    component: "clang".to_string(),
                    version: "r536225".to_string(),
                    llvm: Some("19.0.1".to_string()),
                },
                Pinned {
                    component: "rust".to_string(),
                    version: "1.82.0.p2".to_string(),
                    llvm: None,
                },
            ]
        );

        let home = Home::new(fx.dir("home"));
        let paths = found.materialize(&home).unwrap();
        let names: Vec<&str> = paths.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(names, ["clang", "clang-tools", "rust"]);
        let clang_dir = &paths[0].1;
        assert_eq!(
            fs::read_link(clang_dir.join("bin/clang")).unwrap(),
            fx.root.join("bin/clang")
        );
        assert_eq!(
            fs::read_link(clang_dir.join("lib")).unwrap(),
            fx.root.join("llvm/lib")
        );
        assert!(paths[2].1.join("bin/rustfmt").exists());
        assert_eq!(
            found.materialize(&home).unwrap(),
            paths,
            "an existing directory is reused"
        );
        assert!(found.require("android16-6.12").is_ok());
    }

    #[test]
    fn another_major_fails_the_version_checks() {
        let fx = Fixture::new("major");
        let bin = fx.llvm("18.1.3");
        let cargo = fx.rust("1.97.0", true);
        let host = fx.host();
        let system = vec![bin, cargo];
        let found = probe(
            &gki_612(),
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert_eq!(
            failing(&found),
            ["system clang version", "system rustc version"]
        );
        let clang = found
            .checks
            .iter()
            .find(|c| c.name == "system clang version")
            .unwrap();
        assert!(
            clang
                .detail
                .contains("LLVM 18.1.3, but the pinned clang r536225 is LLVM 19.0.1"),
            "{}",
            clang.detail
        );
        assert!(clang.hint.as_deref().unwrap().contains("LLVM 19"));
        let rust = found
            .checks
            .iter()
            .find(|c| c.name == "system rustc version")
            .unwrap();
        assert!(
            rust.hint
                .as_deref()
                .unwrap()
                .contains("rustup toolchain install 1.82.0 --component rust-src"),
            "{rust:?}"
        );
        let err = found.require("android16-6.12").unwrap_err();
        assert_eq!(
            crate::infra::error::explicit_code(&err),
            Some("toolchain.system_unusable")
        );
        assert!(format!("{err:#}").contains("system clang version"));
    }

    #[test]
    fn missing_programs_and_rust_src_fail() {
        let fx = Fixture::new("missing");
        let bin = fx.llvm("19.1.7");
        fs::remove_file(fx.root.join("llvm/bin/llvm-dwarfdump")).unwrap();
        fs::remove_file(fx.root.join("llvm/bin/llvm-link")).unwrap();
        fs::remove_file(fx.root.join("llvm/lib/libclang.so.1")).unwrap();
        let cargo = fx.rust("1.82.0", false);
        fs::remove_file(cargo.join("bindgen")).unwrap();
        let host = fx.dir("empty-host");
        let system = vec![bin, cargo];
        let found = probe(
            &gki_612(),
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert_eq!(
            failing(&found),
            [
                "system llvm-dwarfdump",
                "system libclang",
                "system bindgen",
                "system rust-src",
                "system make",
                "system m4",
                "system flex",
                "system pahole",
            ],
            "an optional program (llvm-link) does not fail"
        );
    }

    #[test]
    fn without_rust_bindgen_and_libclang_are_optional() {
        let fx = Fixture::new("no-rust");
        let bin = fx.llvm("17.0.2");
        fs::remove_file(fx.root.join("llvm/lib/libclang.so.1")).unwrap();
        let host = fx.host();
        let system = vec![bin];
        let plans = vec![
            plan("clang", "r487747c"),
            plan("clang-tools", ""),
            plan("build-tools", ""),
            plan("kernel-build-tools", ""),
            plan("host-sysroot", ""),
        ];
        let found = probe(
            &plans,
            &expected("17.0.2"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert!(found.failures().is_empty(), "{:#?}", found.checks);
        assert_eq!(found.linked, ["clang"]);
        assert_eq!(found.libclang, None);
    }

    #[test]
    fn an_unknown_pinned_version_or_component_fails() {
        let fx = Fixture::new("unknown");
        let bin = fx.llvm("19.1.7");
        let system = vec![bin];
        let found = probe(
            &[plan("clang", "r536225"), plan("mystery", "")],
            &Expected {
                clang: Some((pinned_clang(), Err("offline".to_string()))),
            },
            &Search {
                system: &system,
                host: &[],
            },
        );
        assert_eq!(failing(&found), ["system clang version", "system mystery"]);
        let none = probe(
            &[plan("clang", "r536225")],
            &Expected::default(),
            &Search {
                system: &system,
                host: &[],
            },
        );
        assert_eq!(failing(&none), ["system clang version"]);
    }

    #[test]
    fn a_wrapped_clang_links_its_real_compiler() {
        let fx = Fixture::new("wrapper");
        let bin = fx.llvm("19.0.1");
        fx.program("llvm/bin/clang.real", "echo real");
        let system = vec![bin];
        let found = probe(
            &[plan("clang", "r536225")],
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: &[],
            },
        );
        assert!(found.failures().is_empty(), "{:#?}", found.checks);
        let real = found.tools.iter().find(|t| t.name == "clang.real");
        assert!(
            real.is_some_and(|t| t.path.ends_with("llvm/bin/clang.real")),
            "{:?}",
            found.tools
        );
        assert!(
            !found.tools.iter().any(|t| t.name == "clang++.real"),
            "only wrappers with a .real program"
        );
        let home = Home::new(fx.dir("home"));
        let paths = found.materialize(&home).unwrap();
        assert!(paths[0].1.join("bin/clang.real").exists());
    }

    #[test]
    fn llvm_programs_of_another_release_fail_or_are_left_out() {
        let fx = Fixture::new("llvm-mix");
        let bin = fx.llvm("19.1.7");
        let cargo = fx.rust("1.82.0", true);
        let host = fx.host();
        // ld.lld (required) and llvm-size (optional) of another release,
        // as when only the clang package of the pinned major is installed.
        fx.program(
            "llvm/bin/ld.lld",
            "echo 'Ubuntu LLD 18.1.3 (compatible with GNU linkers)'",
        );
        fx.program(
            "llvm/bin/llvm-size",
            "printf 'LLVM (http://llvm.org/):\\n  LLVM version 18.1.3\\n'",
        );
        // llvm-ar that cannot say which release it is.
        fx.program("llvm/bin/llvm-ar", "exit 1");
        let system = vec![bin, cargo];
        let found = probe(
            &gki_612(),
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert_eq!(failing(&found), ["system ld.lld", "system llvm-ar"]);
        let lld = found
            .checks
            .iter()
            .find(|c| c.name == "system ld.lld")
            .unwrap();
        assert!(
            lld.detail.contains("LLVM 18.1.3, but clang is LLVM 19"),
            "{}",
            lld.detail
        );
        let size = found
            .checks
            .iter()
            .find(|c| c.name == "system llvm-size")
            .unwrap();
        assert_eq!(size.status, CheckLevel::Warn);
        assert!(!found.tools.iter().any(|t| t.name == "llvm-size"));
        let nm = found.tools.iter().find(|t| t.name == "llvm-nm").unwrap();
        assert_eq!(nm.version, "LLVM 19.1.7");
    }

    #[test]
    fn programs_that_cannot_report_a_version_fail() {
        let fx = Fixture::new("no-version");
        let bin = fx.llvm("19.1.7");
        let cargo = fx.rust("1.82.0", true);
        let host = fx.host();
        fx.program(
            "cargo/bindgen",
            "echo 'error while loading shared libraries' >&2; exit 127",
        );
        fx.program("host/pahole", "exit 1");
        let system = vec![bin, cargo];
        let search = Search {
            system: &system,
            host: std::slice::from_ref(&host),
        };
        let found = probe(&gki_612(), &expected("19.0.1"), &search);
        assert_eq!(failing(&found), ["system bindgen", "system pahole"]);
        assert!(!found.tools.iter().any(|t| t.name == "bindgen"));
        // Without Rust a broken bindgen is only a warning.
        let plans: Vec<ComponentPlan> = gki_612()
            .into_iter()
            .filter(|p| p.component != "rust")
            .collect();
        let found = probe(&plans, &expected("19.0.1"), &search);
        assert_eq!(failing(&found), ["system pahole"]);
    }

    #[test]
    fn a_dangling_libclang_link_is_not_libclang() {
        let fx = Fixture::new("libclang-link");
        let bin = fx.llvm("19.1.7");
        let cargo = fx.rust("1.82.0", true);
        let host = fx.host();
        fs::remove_file(fx.root.join("llvm/lib/libclang.so.1")).unwrap();
        symlink(
            fx.root.join("missing.so"),
            fx.root.join("llvm/lib/libclang.so"),
        )
        .unwrap();
        let system = vec![bin, cargo];
        let found = probe(
            &gki_612(),
            &expected("19.0.1"),
            &Search {
                system: &system,
                host: std::slice::from_ref(&host),
            },
        );
        assert_eq!(failing(&found), ["system libclang"]);
    }

    #[test]
    fn the_hash_follows_the_programs() {
        let fx = Fixture::new("hash");
        let bin = fx.llvm("19.1.7");
        let system = vec![bin];
        let search = Search {
            system: &system,
            host: &[],
        };
        let plans = [plan("clang", "r536225")];
        let first = probe(&plans, &expected("19.0.1"), &search).hash();
        assert_eq!(first, probe(&plans, &expected("19.0.1"), &search).hash());
        fx.program("llvm/bin/clang", "echo 'Debian clang version 19.1.8 (1)'");
        let second = probe(&plans, &expected("19.0.1"), &search).hash();
        assert_ne!(first, second);
        // An upgrade in place that keeps every version banner.
        fx.program(
            "llvm/bin/ld.lld",
            "echo 'Debian clang version 19.1.7 (3)' # rebuilt",
        );
        let third = probe(&plans, &expected("19.0.1"), &search).hash();
        assert_ne!(second, third);
        fs::write(fx.root.join("llvm/lib/libclang.so.1"), b"rebuilt").unwrap();
        assert_ne!(third, probe(&plans, &expected("19.0.1"), &search).hash());
    }

    struct OneFile(&'static str);

    impl Fetcher for OneFile {
        fn fetch(&self, repo: &str, reference: &GitRef, path: &str) -> Result<String, FetchError> {
            assert!(repo.ends_with("clang/host/linux-x86"), "{repo}");
            assert_eq!(
                reference,
                &GitRef::Commit("77c95e8253c2c82ffd4fee92c0ad9f5ac1e8ca04".to_string())
            );
            assert_eq!(path, "clang-r536225/AndroidVersion.txt");
            Ok(self.0.to_string())
        }
        fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, FetchError> {
            unreachable!()
        }
        fn resolve_ref(&self, _: &str, _: &GitRef) -> Result<String, FetchError> {
            unreachable!()
        }
        fn tree_entries(&self, _: &str, _: &str, _: &str) -> Result<Vec<TreeEntry>, FetchError> {
            unreachable!()
        }
    }

    struct Offline;

    impl Fetcher for Offline {
        fn fetch(&self, _: &str, _: &GitRef, _: &str) -> Result<String, FetchError> {
            panic!("the installed or cached version must be used")
        }
        fn tags(&self, _: &str, _: &str) -> Result<Vec<String>, FetchError> {
            unreachable!()
        }
        fn resolve_ref(&self, _: &str, _: &GitRef) -> Result<String, FetchError> {
            unreachable!()
        }
        fn tree_entries(&self, _: &str, _: &str, _: &str) -> Result<Vec<TreeEntry>, FetchError> {
            unreachable!()
        }
    }

    #[test]
    fn the_pinned_llvm_version_is_fetched_once_and_cached() {
        let fx = Fixture::new("pinned");
        let home = Home::new(fx.dir("home"));
        let clang = pinned_clang();
        let fetched = pinned_llvm(&home, &OneFile("19.0.1\nbased on r536225\n"), &clang).unwrap();
        assert_eq!(fetched, "19.0.1");
        assert_eq!(pinned_llvm(&home, &Offline, &clang).unwrap(), "19.0.1");

        let installed_home = Home::new(fx.dir("installed"));
        let dir = installed_home
            .join(toolchain::toolchain_dir(
                "clang",
                &clang.commit,
                &clang.subdir,
            ))
            .unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(ANDROID_VERSION_FILE), "19.0.1\n").unwrap();
        assert_eq!(
            pinned_llvm(&installed_home, &Offline, &clang).unwrap(),
            "19.0.1"
        );

        let bad = Home::new(fx.dir("bad"));
        assert!(pinned_llvm(&bad, &OneFile("not a version\n"), &clang).is_err());
        assert!(
            !bad.join(SYSTEM_DIR).unwrap().exists(),
            "an unreadable answer is not cached"
        );
    }
}
