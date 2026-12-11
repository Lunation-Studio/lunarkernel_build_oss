// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{self, Container as ContainerConfig};
use crate::infra::container::{self, ImageSpec, Podman};
use crate::infra::error::{ErrorDetails, ErrorExt};
use crate::infra::exec::{self, Stream};
use crate::infra::home::Home;
use crate::source::content;

pub const CONTAINER_SRC: &str = "/lunar/src";
pub const CONTAINER_OUT: &str = "/lunar/out";
pub const CONTAINER_CCACHE: &str = "/lunar/ccache";
pub const CONTAINER_MODULES: &str = "/lunar/mod";
pub const CONTAINER_HOME: &str = "/lunar/home";
pub const CONTAINER_TMP: &str = "/lunar/tmp";
pub const CONTAINER_HOSTBIN: &str = "/lunar/hostbin";
pub const CONTAINER_TOOLCHAINS: &str = "/lunar/toolchains";

const CONTAINER_SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const HOST_SEARCH_DIRS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];

pub const LINKED_COMPONENT_TOOLS: &[(&str, &[&str])] = &[
    ("build-tools", &["make", "m4", "flex"]),
    ("kernel-build-tools", &["pahole"]),
];

pub const HOST_TOOLS: &[&str] = &[
    "awk",
    "base64",
    "basename",
    "bash",
    "bc",
    "bison",
    "cat",
    "ccache",
    "chmod",
    "cmp",
    "comm",
    "cp",
    "cpio",
    "cut",
    "date",
    "dd",
    "depmod",
    "diff",
    "dirname",
    "echo",
    "env",
    "expr",
    "false",
    "find",
    "getconf",
    "git",
    "grep",
    "gzip",
    "head",
    "hostname",
    "id",
    "install",
    "join",
    "ln",
    "ls",
    "lz4",
    "md5sum",
    "mkdir",
    "mktemp",
    "mv",
    "nproc",
    "od",
    "openssl",
    "paste",
    "patch",
    "perl",
    "printf",
    "pwd",
    "python3",
    "readlink",
    "realpath",
    "rev",
    "rm",
    "rmdir",
    "rsync",
    "sed",
    "seq",
    "sh",
    "sha1sum",
    "sha256sum",
    "sleep",
    "sort",
    "stat",
    "tac",
    "tail",
    "tar",
    "tee",
    "test",
    "timeout",
    "touch",
    "tr",
    "true",
    "truncate",
    "uname",
    "uniq",
    "wc",
    "xargs",
    "xz",
    "zcat",
    "zstd",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunnerKind {
    Container,
    Host,
}

impl RunnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RunnerKind::Container => "container",
            RunnerKind::Host => "host",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Mounts {
    pub src: PathBuf,
    pub out: PathBuf,
    pub toolchains: Vec<(String, PathBuf)>,
    pub ccache: Option<PathBuf>,
    pub modules: Option<PathBuf>,
    pub home: PathBuf,
    pub tmp: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub src: PathBuf,
    pub out: PathBuf,
    pub ccache: Option<PathBuf>,
    pub modules: Option<PathBuf>,
    pub home: PathBuf,
    pub tmp: PathBuf,
    pub hostbin: PathBuf,
    pub toolchains: Vec<(String, PathBuf)>,
    pub path_dirs: Vec<PathBuf>,
}

impl View {
    pub fn toolchain(&self, component: &str) -> Option<&Path> {
        self.toolchains
            .iter()
            .find(|(name, _)| name == component)
            .map(|(_, path)| path.as_path())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunSpec {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub workdir: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub tee: bool,
    pub capture: bool,
    pub network: bool,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: Option<i32>,
    pub seconds: f64,
    pub stdout: String,
    pub log: Option<PathBuf>,
    pub warnings: Vec<String>,
}

impl RunOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentRoot {
    pub name: String,
    pub host: PathBuf,
    pub view: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostLink {
    pub name: String,
    pub target: PathBuf,
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostbinPlan {
    pub links: Vec<HostLink>,
    pub missing: Vec<String>,
}

impl HostbinPlan {
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        for link in &self.links {
            hasher.update(link.name.as_bytes());
            hasher.update([0]);
            hasher.update(link.target.as_os_str().as_encoded_bytes());
            hasher.update(*b"\n");
        }
        content::hex(&hasher.finalize())[..12].to_string()
    }
}

pub fn plan_hostbin(
    components: &[ComponentRoot],
    host_search: Option<&[PathBuf]>,
    is_executable: &dyn Fn(&Path) -> bool,
) -> HostbinPlan {
    let mut plan = HostbinPlan::default();
    let mut linked: BTreeMap<String, HostLink> = BTreeMap::new();
    for (component, tools) in LINKED_COMPONENT_TOOLS {
        let Some(root) = components.iter().find(|c| c.name == *component) else {
            continue;
        };
        for tool in *tools {
            if is_executable(&root.host.join("bin").join(tool)) {
                linked.insert(
                    (*tool).to_string(),
                    HostLink {
                        name: (*tool).to_string(),
                        target: root.view.join("bin").join(tool),
                        origin: (*component).to_string(),
                    },
                );
            } else if host_search.is_none() {
                plan.missing.push((*tool).to_string());
            }
        }
    }
    if let Some(dirs) = host_search {
        for tool in HOST_TOOLS.iter().copied().chain(
            LINKED_COMPONENT_TOOLS
                .iter()
                .flat_map(|(_, t)| t.iter().copied()),
        ) {
            if linked.contains_key(tool) {
                continue;
            }
            match dirs
                .iter()
                .map(|dir| dir.join(tool))
                .find(|path| is_executable(path))
            {
                Some(target) => {
                    linked.insert(
                        tool.to_string(),
                        HostLink {
                            name: tool.to_string(),
                            target,
                            origin: "host".to_string(),
                        },
                    );
                }
                None => plan.missing.push(tool.to_string()),
            }
        }
    }
    plan.links = linked.into_values().collect();
    plan.missing.sort();
    plan.missing.dedup();
    plan
}

pub fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn host_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = HOST_SEARCH_DIRS.iter().map(PathBuf::from).collect();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

pub fn write_hostbin(home: &Home, plan: &HostbinPlan) -> Result<PathBuf> {
    let relative = format!("hostbin/{}", plan.digest());
    let target = home.join(&relative)?;
    if target.is_dir() {
        return Ok(target);
    }
    let stage = home.join(format!("hostbin/.{}.{}", plan.digest(), std::process::id()))?;
    home.remove_tree(format!("hostbin/.{}.{}", plan.digest(), std::process::id()))?;
    fs::create_dir_all(&stage).with_context(|| format!("cannot create {}", stage.display()))?;
    for link in &plan.links {
        symlink(&link.target, stage.join(&link.name))
            .with_context(|| format!("cannot link {} in {}", link.name, stage.display()))?;
    }
    if let Err(err) = fs::rename(&stage, &target) {
        let _ = fs::remove_dir_all(&stage);
        if !target.is_dir() {
            return Err(err).with_context(|| format!("cannot create {}", target.display()));
        }
    }
    Ok(target)
}

fn tool_dirs(toolchains: &[(String, PathBuf)]) -> Vec<PathBuf> {
    toolchains
        .iter()
        .filter(|(name, _)| !LINKED_COMPONENT_TOOLS.iter().any(|(c, _)| c == name))
        .map(|(_, path)| path.join("bin"))
        .collect()
}

pub fn host_view(mounts: &Mounts, hostbin: &Path) -> View {
    let path_dirs = tool_dirs(&mounts.toolchains)
        .into_iter()
        .filter(|dir| dir.is_dir())
        .collect();
    View {
        src: mounts.src.clone(),
        out: mounts.out.clone(),
        ccache: mounts.ccache.clone(),
        modules: mounts.modules.clone(),
        home: mounts.home.clone(),
        tmp: mounts.tmp.clone(),
        hostbin: hostbin.to_path_buf(),
        toolchains: mounts.toolchains.clone(),
        path_dirs,
    }
}

pub fn container_view(mounts: &Mounts) -> View {
    let toolchains: Vec<(String, PathBuf)> = mounts
        .toolchains
        .iter()
        .map(|(name, _)| (name.clone(), Path::new(CONTAINER_TOOLCHAINS).join(name)))
        .collect();
    let path_dirs = mounts
        .toolchains
        .iter()
        .zip(&toolchains)
        .filter(|((name, _), _)| !LINKED_COMPONENT_TOOLS.iter().any(|(c, _)| c == name))
        .filter(|((_, host), _)| host.join("bin").is_dir())
        .map(|(_, (_, view))| view.join("bin"))
        .collect();
    View {
        src: PathBuf::from(CONTAINER_SRC),
        out: PathBuf::from(CONTAINER_OUT),
        ccache: mounts
            .ccache
            .as_ref()
            .map(|_| PathBuf::from(CONTAINER_CCACHE)),
        modules: mounts
            .modules
            .as_ref()
            .map(|_| PathBuf::from(CONTAINER_MODULES)),
        home: PathBuf::from(CONTAINER_HOME),
        tmp: PathBuf::from(CONTAINER_TMP),
        hostbin: PathBuf::from(CONTAINER_HOSTBIN),
        toolchains,
        path_dirs,
    }
}

fn join_path(dirs: &[PathBuf], tail: &[&str]) -> String {
    dirs.iter()
        .map(|d| d.to_string_lossy().into_owned())
        .chain(tail.iter().map(|s| s.to_string()))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn container_path(view: &View) -> String {
    let mut dirs = view.path_dirs.clone();
    dirs.push(view.hostbin.clone());
    join_path(&dirs, &[CONTAINER_SYSTEM_PATH])
}

pub fn host_path(view: &View) -> String {
    let mut dirs = view.path_dirs.clone();
    dirs.push(view.hostbin.clone());
    join_path(&dirs, &[])
}

/// The variable that marks every process of a `lunar mcp` job
/// (docs/en/spec/mcp.md). The build environment keeps it, so that a cancelled,
/// timed-out or lost job also finds what the runner started (make, the
/// compilers, QEMU, the processes of a container).
pub const JOB_MARKER: &str = "LUNAR_MCP_JOB";

/// The [`JOB_MARKER`] entry for the build environment, from lunar's own
/// value: none without one, or for a value that is not one line of text.
fn job_marker(value: Option<std::ffi::OsString>) -> Option<(String, String)> {
    let value = value?.into_string().ok()?;
    let plain = !value.is_empty() && !value.contains(['\0', '\n']);
    plain.then(|| (JOB_MARKER.to_string(), value))
}

pub fn normalized_env(
    view: &View,
    path: &str,
    extra: &[(String, String)],
) -> Result<Vec<(String, String)>> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    env.insert("TZ".into(), "UTC".into());
    env.insert("LANG".into(), "C.UTF-8".into());
    env.insert("LC_ALL".into(), "C.UTF-8".into());
    env.insert("HOME".into(), view.home.to_string_lossy().into_owned());
    env.insert("TMPDIR".into(), view.tmp.to_string_lossy().into_owned());
    for (key, value) in extra {
        match key.as_str() {
            "BUILD_NUMBER" => {
                return Err(
                    anyhow::anyhow!("BUILD_NUMBER must never be set for a build").coded(
                        ErrorDetails::default()
                            .hint("remove BUILD_NUMBER from the extra environment"),
                    ),
                );
            }
            "PATH" => {
                return Err(anyhow::anyhow!(
                    "PATH is managed by the runner and cannot be overridden"
                )
                .coded(ErrorDetails::default().hint("remove PATH from the extra environment")));
            }
            _ => {}
        }
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(anyhow::anyhow!("invalid environment variable name {key:?}")
                .coded(ErrorDetails::default().hint("use a nonempty environment name without equals signs or NUL bytes and a value without NUL bytes")));
        }
        env.insert(key.clone(), value.clone());
    }
    env.extend(job_marker(std::env::var_os(JOB_MARKER)));
    env.insert("PATH".into(), path.to_string());
    Ok(env.into_iter().collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub host: PathBuf,
    pub view: PathBuf,
    pub read_only: bool,
}

pub fn container_binds(mounts: &Mounts, view: &View, hostbin: &Path) -> Vec<Bind> {
    let mut binds = vec![
        Bind {
            host: mounts.src.clone(),
            view: view.src.clone(),
            read_only: true,
        },
        Bind {
            host: mounts.out.clone(),
            view: view.out.clone(),
            read_only: false,
        },
    ];
    for ((_, host), (_, inside)) in mounts.toolchains.iter().zip(&view.toolchains) {
        binds.push(Bind {
            host: host.clone(),
            view: inside.clone(),
            read_only: true,
        });
    }
    if let (Some(host), Some(inside)) = (&mounts.ccache, &view.ccache) {
        binds.push(Bind {
            host: host.clone(),
            view: inside.clone(),
            read_only: false,
        });
    }
    if let (Some(host), Some(inside)) = (&mounts.modules, &view.modules) {
        binds.push(Bind {
            host: host.clone(),
            view: inside.clone(),
            read_only: false,
        });
    }
    binds.push(Bind {
        host: mounts.home.clone(),
        view: view.home.clone(),
        read_only: false,
    });
    binds.push(Bind {
        host: mounts.tmp.clone(),
        view: view.tmp.clone(),
        read_only: false,
    });
    binds.push(Bind {
        host: hostbin.to_path_buf(),
        view: view.hostbin.clone(),
        read_only: true,
    });
    binds
}

pub fn podman_run_args(
    image: &str,
    binds: &[Bind],
    workdir: &Path,
    env: &[(String, String)],
    network: bool,
    argv: &[String],
) -> Result<Vec<String>> {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--pull=never",
        "--userns=keep-id",
        "--security-opt",
        "label=disable",
        "--log-driver=none",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(
        if network {
            "--network=host"
        } else {
            "--network=none"
        }
        .to_string(),
    );
    args.push("--workdir".to_string());
    args.push(workdir.to_string_lossy().into_owned());
    for bind in binds {
        let host = bind.host.to_string_lossy();
        if host.contains(':') || host.contains(',') {
            return Err(
                anyhow::anyhow!("cannot mount {host}: the path contains ':' or ','").coded(
                    ErrorDetails::default()
                        .hint("move the mounted directory to a path without colons or commas"),
                ),
            );
        }
        args.push("--volume".to_string());
        args.push(format!(
            "{host}:{}:{}",
            bind.view.display(),
            if bind.read_only { "ro" } else { "rw" }
        ));
    }
    for (key, value) in env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push(image.to_string());
    args.extend(argv.iter().cloned());
    Ok(args)
}

#[derive(Debug, Clone)]
pub struct ContainerRunner {
    pub home: Home,
    pub podman: Podman,
    pub image: ImageSpec,
}

#[derive(Debug, Clone)]
pub struct HostRunner {
    pub home: Home,
    pub search_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum Runner {
    Container(ContainerRunner),
    Host(HostRunner),
}

pub struct SelectContext<'a> {
    pub home: &'a Home,
    pub container: &'a ContainerConfig,
}

impl Runner {
    pub fn select(choice: config::Runner, ctx: &SelectContext) -> Result<Runner> {
        let host = || {
            Runner::Host(HostRunner {
                home: ctx.home.clone(),
                search_dirs: host_search_dirs(),
            })
        };
        let container = || -> Result<Runner> {
            Ok(Runner::Container(ContainerRunner {
                home: ctx.home.clone(),
                podman: Podman::new(ctx.home, ctx.container.storage_driver)?,
                image: container::load_image(ctx.home, &ctx.container.image)?,
            }))
        };
        match choice {
            config::Runner::Host => Ok(host()),
            config::Runner::Container => {
                if container::resolve_engine(ctx.container.engine)?.is_none() {
                    return Err(anyhow::anyhow!(
                        "runner = container but no container engine is available (install podman)"
                    )
                    .coded(
                        ErrorDetails::new("container.engine_missing")
                            .hint("install podman and make it available in PATH")
                            .next("lunar container status"),
                    ));
                }
                container()
            }
            config::Runner::Auto => {
                if container::resolve_engine(ctx.container.engine)?.is_some() {
                    container()
                } else {
                    Ok(host())
                }
            }
        }
    }

    pub fn kind(&self) -> RunnerKind {
        match self {
            Runner::Container(_) => RunnerKind::Container,
            Runner::Host(_) => RunnerKind::Host,
        }
    }

    /// The container image a command runs in (empty for the host), for
    /// cache keys of trees built by the runner.
    pub fn image_reference(&self) -> &str {
        match self {
            Runner::Container(runner) => &runner.image.reference,
            Runner::Host(_) => "",
        }
    }

    pub fn view(&self, mounts: &Mounts) -> Result<View> {
        match self {
            Runner::Container(_) => Ok(container_view(mounts)),
            Runner::Host(runner) => {
                let plan = runner.plan(mounts);
                Ok(host_view(
                    mounts,
                    &runner.home.join(format!("hostbin/{}", plan.digest()))?,
                ))
            }
        }
    }

    pub fn run(&self, mounts: &Mounts, spec: &RunSpec) -> Result<RunOutcome> {
        if spec.argv.is_empty() {
            bail!("empty command");
        }
        validate_mounts(mounts)?;
        match self {
            Runner::Container(runner) => runner.run(mounts, spec),
            Runner::Host(runner) => runner.run(mounts, spec),
        }
    }
}

fn validate_mounts(mounts: &Mounts) -> Result<()> {
    if !mounts.src.is_dir() {
        return Err(
            anyhow::anyhow!("source directory {} does not exist", mounts.src.display()).coded(
                ErrorDetails::default()
                    .hint("fetch the source or choose an existing source directory"),
            ),
        );
    }
    for (name, path) in &mounts.toolchains {
        if !path.is_dir() {
            return Err(anyhow::anyhow!(
                "toolchain {name} is not installed at {}; run `lunar toolchain fetch`",
                path.display()
            )
            .coded(
                ErrorDetails::new("toolchain.not_installed")
                    .hint("fetch the locked toolchain before running this command")
                    .next("lunar toolchain fetch --all"),
            ));
        }
    }
    for dir in [&mounts.out, &mounts.home, &mounts.tmp]
        .into_iter()
        .chain(mounts.ccache.as_ref())
        .chain(mounts.modules.as_ref())
    {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    Ok(())
}

fn components(mounts: &Mounts, view: &View) -> Vec<ComponentRoot> {
    mounts
        .toolchains
        .iter()
        .zip(&view.toolchains)
        .map(|((name, host), (_, inside))| ComponentRoot {
            name: name.clone(),
            host: host.clone(),
            view: inside.clone(),
        })
        .collect()
}

impl HostRunner {
    fn plan(&self, mounts: &Mounts) -> HostbinPlan {
        let roots: Vec<ComponentRoot> = mounts
            .toolchains
            .iter()
            .map(|(name, path)| ComponentRoot {
                name: name.clone(),
                host: path.clone(),
                view: path.clone(),
            })
            .collect();
        plan_hostbin(&roots, Some(&self.search_dirs), &is_executable_file)
    }

    fn run(&self, mounts: &Mounts, spec: &RunSpec) -> Result<RunOutcome> {
        let plan = self.plan(mounts);
        let hostbin = write_hostbin(&self.home, &plan)?;
        let view = host_view(mounts, &hostbin);
        let path = host_path(&view);
        let env = normalized_env(&view, &path, &spec.env)?;
        let program = resolve_program(&spec.argv[0], &view);
        let mut command = Command::new(&program);
        command
            .args(&spec.argv[1..])
            .env_clear()
            .envs(env)
            .current_dir(spec.workdir.as_deref().unwrap_or(&view.out));
        let executed = exec::run(
            command,
            Stream {
                log: spec.log.as_deref(),
                tee: spec.tee,
                capture: spec.capture,
            },
        )?;
        Ok(RunOutcome {
            exit_code: executed.exit_code,
            seconds: executed.seconds,
            stdout: executed.stdout,
            log: spec.log.clone(),
            warnings: plan
                .missing
                .iter()
                .map(|tool| format!("host tool {tool} not found; it is missing from the host PATH"))
                .collect(),
        })
    }
}

fn resolve_program(program: &str, view: &View) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    view.path_dirs
        .iter()
        .chain([&view.hostbin])
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.exists())
        .unwrap_or_else(|| PathBuf::from(program))
}

impl ContainerRunner {
    fn run(&self, mounts: &Mounts, spec: &RunSpec) -> Result<RunOutcome> {
        self.podman.prepare()?;
        if !self.podman.image_exists(&self.image.reference)? {
            return Err(anyhow::anyhow!(
                "container image {} is not built; run `lunar container build`",
                self.image.reference
            )
            .coded(
                ErrorDetails::new("container.image_missing")
                    .hint("build the configured container image before using the container runner")
                    .next("lunar container build"),
            ));
        }
        let view = container_view(mounts);
        let roots = components(mounts, &view);
        let plan = plan_hostbin(&roots, None, &is_executable_file);
        let hostbin = write_hostbin(&self.home, &plan)?;
        let env = normalized_env(&view, &container_path(&view), &spec.env)?;
        let binds = container_binds(mounts, &view, &hostbin);
        let workdir = spec.workdir.as_deref().unwrap_or(&view.out);
        let args = podman_run_args(
            &self.image.reference,
            &binds,
            workdir,
            &env,
            spec.network,
            &spec.argv,
        )?;
        let mut command = self.podman.command();
        command.args(args);
        let executed = exec::run(
            command,
            Stream {
                log: spec.log.as_deref(),
                tee: spec.tee,
                capture: spec.capture,
            },
        )?;
        if executed.exit_code == Some(125) {
            return Err(match &spec.log {
                Some(log) => exec::failure_with("podman run", executed.exit_code, log, |_| {
                    Some(container::run_failure_details())
                }),
                None => {
                    anyhow::anyhow!("podman run failed (exit 125) for {}", self.image.reference)
                        .coded(container::run_failure_details().at(self.image.reference.clone()))
                }
            });
        }
        Ok(RunOutcome {
            exit_code: executed.exit_code,
            seconds: executed.seconds,
            stdout: executed.stdout,
            log: spec.log.clone(),
            warnings: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_marker_reaches_the_build_environment_as_given() {
        let marker = "20261210T000000Z-0a1f.0123456789abcdef";
        assert_eq!(
            job_marker(Some(marker.into())),
            Some((JOB_MARKER.to_string(), marker.to_string()))
        );
        for value in ["", "a\nb"] {
            assert_eq!(job_marker(Some(value.into())), None, "{value:?}");
        }
        assert_eq!(job_marker(None), None);
    }
}
