// SPDX-License-Identifier: Apache-2.0
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{Engine, StorageDriver};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::exec::{self, Stream};
use crate::infra::home::Home;
use crate::source::content;
use crate::tool::template;

/// Where the Containerfile compiled into lunar is written before a build,
/// relative to LUNAR_HOME; its directory is the build context.
pub const CONTAINERFILE: &str = "container/Containerfile";
pub const BUILD_LOG: &str = "logs/container-build.log";
pub const PODMAN: &str = "podman";

pub(super) fn run_failure_details() -> ErrorDetails {
    ErrorDetails::new("container.run_failed")
        .hint("check podman storage, cgroups and mounts with lunar container status, then retry")
        .next("lunar container status")
        .next("lunar doctor")
}

const TAG_LENGTH: usize = 12;

const REMOVED_ENV: &[&str] = &[
    "CONTAINER_HOST",
    "CONTAINER_CONNECTION",
    "CONTAINER_SSHKEY",
    "CONTAINERS_CONF_OVERRIDE",
    "CONTAINERS_REGISTRIES_CONF",
    "CONTAINERS_STORAGE_CONF",
    "CONTAINERS_CONF",
    "REGISTRY_AUTH_FILE",
    "STORAGE_DRIVER",
    "STORAGE_OPTS",
    "DOCKER_HOST",
];

pub fn image_tag(containerfile: &[u8]) -> String {
    content::hex(&Sha256::digest(containerfile))[..TAG_LENGTH].to_string()
}

pub fn image_reference(name: &str, containerfile: &[u8]) -> String {
    format!("localhost/{name}:{}", image_tag(containerfile))
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageSpec {
    pub reference: String,
    pub tag: String,
    pub containerfile: PathBuf,
    pub context: PathBuf,
}

/// The image of the Containerfile compiled into lunar
/// ([`template::CONTAINERFILE`]). The file is written to
/// `LUNAR_HOME/container/` only when the image is built.
pub fn load_image(home: &Home, name: &str) -> Result<ImageSpec> {
    let containerfile = home.join(CONTAINERFILE)?;
    let bytes = template::CONTAINERFILE.as_bytes();
    Ok(ImageSpec {
        reference: image_reference(name, bytes),
        tag: image_tag(bytes),
        context: containerfile
            .parent()
            .map_or_else(|| home.root().to_path_buf(), Path::to_path_buf),
        containerfile,
    })
}

pub fn podman_version() -> Option<String> {
    let output = Command::new(PODMAN).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    Some(
        line.strip_prefix("podman version ")
            .unwrap_or(line)
            .to_string(),
    )
}

pub fn resolve_engine(engine: Engine) -> Result<Option<String>> {
    match engine {
        Engine::Docker => Err(ConfigError::new(
            "container.engine = \"docker\" is not supported yet; use \"podman\" or \"auto\"",
        )
        .with_at(crate::infra::error::location(
            "lunar.toml",
            None,
            Some("container.engine"),
        ))
        .with_code("container.engine_unsupported")
        .with_hint("set container.engine to podman or auto in lunar.toml")
        .with_next("lunar container status")
        .into()),
        Engine::Podman => match podman_version() {
            Some(version) => Ok(Some(version)),
            None => Err(anyhow!(
                "container.engine = \"podman\" but podman is not available in PATH"
            )
            .coded(
                ErrorDetails::new("container.engine_missing")
                    .hint("install podman and make it available in PATH")
                    .next("lunar container status"),
            )),
        },
        Engine::Auto => Ok(podman_version()),
    }
}

#[derive(Debug, Clone)]
pub struct Podman {
    storage: PathBuf,
    run: PathBuf,
    tmp: PathBuf,
    conf: PathBuf,
    xdg: PathBuf,
    driver: StorageDriver,
}

impl Podman {
    pub fn new(home: &Home, driver: StorageDriver) -> Result<Self> {
        Ok(Self {
            storage: home.join("podman/storage")?,
            run: home.join("podman/run")?,
            tmp: home.join("podman/tmp")?,
            conf: home.join("podman/conf")?,
            xdg: home.join("podman/xdg")?,
            driver,
        })
    }

    pub fn storage_dir(&self) -> &Path {
        &self.storage
    }

    pub fn root_dir(&self) -> PathBuf {
        self.storage
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.storage.clone())
    }

    pub fn runtime_root(&self) -> PathBuf {
        self.run.join("runc")
    }

    pub fn driver(&self) -> StorageDriver {
        self.driver
    }

    pub fn prepare(&self) -> Result<()> {
        for dir in [
            &self.storage,
            &self.run,
            &self.runtime_root(),
            &self.tmp,
            &self.conf,
            &self.xdg.join("data"),
            &self.xdg.join("cache"),
            &self.xdg.join("config"),
        ] {
            fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        for (name, text) in self.config_files() {
            let path = self.conf.join(name);
            if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                fs::write(&path, text)
                    .with_context(|| format!("cannot write {}", path.display()))?;
            }
        }
        Ok(())
    }

    pub fn config_files(&self) -> Vec<(&'static str, String)> {
        let containers = format!(
            "[containers]\nlog_driver = \"k8s-file\"\n\n[engine]\nevents_logger = \"file\"\nimage_copy_tmp_dir = {}\n",
            quote(&self.tmp)
        );
        let storage = format!(
            "[storage]\ndriver = \"{}\"\ngraphroot = {}\nrunroot = {}\n",
            self.driver.as_str(),
            quote(&self.storage),
            quote(&self.run)
        );
        let registries = "unqualified-search-registries = []\n".to_string();
        vec![
            ("containers.conf", containers),
            ("storage.conf", storage),
            ("registries.conf", registries),
        ]
    }

    pub fn global_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        for (flag, value) in [
            ("--root", self.storage.as_os_str()),
            ("--runroot", self.run.as_os_str()),
            ("--tmpdir", self.tmp.as_os_str()),
        ] {
            args.push(flag.into());
            args.push(value.to_os_string());
        }
        for (flag, value) in [
            ("--storage-driver", self.driver.as_str()),
            ("--events-backend", "file"),
            ("--cgroup-manager", "cgroupfs"),
        ] {
            args.push(flag.into());
            args.push(value.into());
        }
        args.push("--runtime-flag".into());
        let mut runtime_root = OsString::from("root=");
        runtime_root.push(self.runtime_root());
        args.push(runtime_root);
        args
    }

    pub fn env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("CONTAINERS_CONF", self.conf.join("containers.conf").into()),
            (
                "CONTAINERS_STORAGE_CONF",
                self.conf.join("storage.conf").into(),
            ),
            (
                "CONTAINERS_REGISTRIES_CONF",
                self.conf.join("registries.conf").into(),
            ),
            ("TMPDIR", self.tmp.clone().into()),
            ("XDG_DATA_HOME", self.xdg.join("data").into()),
            ("XDG_CACHE_HOME", self.xdg.join("cache").into()),
            ("XDG_CONFIG_HOME", self.xdg.join("config").into()),
        ]
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(PODMAN);
        command.args(self.global_args());
        for key in REMOVED_ENV {
            command.env_remove(key);
        }
        for (key, value) in self.env() {
            command.env(key, value);
        }
        command
    }

    pub fn output(&self, args: &[&str]) -> Result<String> {
        let subcommand = args.first().copied().unwrap_or("");
        let details = || {
            let command = match args {
                ["image", action, ..] => format!("podman image {action}"),
                _ => format!("podman {subcommand}"),
            };
            run_failure_details().at(command)
        };
        let output = self
            .command()
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .context("cannot run podman")
            .map_err(|err| err.coded(details()))?;
        if !output.status.success() {
            return Err(anyhow!(
                "podman {subcommand} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .coded(details()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub fn image_exists(&self, reference: &str) -> Result<bool> {
        let details = || run_failure_details().at("podman image exists");
        let output = self
            .command()
            .args(["image", "exists", reference])
            .stdin(std::process::Stdio::null())
            .output()
            .context("cannot run podman")
            .map_err(|err| err.coded(details()))?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(anyhow!(
                "podman image exists failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .coded(details())),
        }
    }

    pub fn image_size(&self, reference: &str) -> Result<u64> {
        self.output(&["image", "inspect", "--format", "{{.Size}}", reference])?
            .parse()
            .context("unexpected image size from podman")
    }

    pub fn active_driver(&self) -> Result<String> {
        self.output(&["info", "--format", "{{.Store.GraphDriverName}}"])
    }

    pub fn build_args(&self, spec: &ImageSpec) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["build", "--network=host", "--force-rm", "--tag"]
            .iter()
            .map(OsString::from)
            .collect();
        args.push(spec.reference.clone().into());
        args.push("--file".into());
        args.push(spec.containerfile.clone().into());
        args.push(spec.context.clone().into());
        args
    }
}

fn quote(path: &Path) -> String {
    toml::Value::String(path.to_string_lossy().into_owned()).to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct BuiltImage {
    pub reference: String,
    pub containerfile_sha256: String,
    pub driver: String,
    pub image_bytes: u64,
    pub storage_bytes: u64,
    pub seconds: f64,
    pub log: String,
    pub storage: String,
}

pub fn build_image(
    home: &Home,
    podman: &Podman,
    spec: &ImageSpec,
    tee: bool,
) -> Result<BuiltImage> {
    podman.prepare()?;
    let bytes = template::CONTAINERFILE.as_bytes();
    fs::create_dir_all(&spec.context)
        .with_context(|| format!("cannot create {}", spec.context.display()))?;
    fs::write(&spec.containerfile, bytes)
        .with_context(|| format!("cannot write {}", spec.containerfile.display()))?;
    let log = home.join(BUILD_LOG)?;
    let mut command = podman.command();
    command.args(podman.build_args(spec));
    let executed = exec::run(
        command,
        Stream {
            log: Some(&log),
            tee,
            capture: false,
        },
    )?;
    if !executed.success() {
        return Err(exec::failure_with(
            "podman build",
            executed.exit_code,
            &log,
            |_| {
                Some(
                ErrorDetails::new("container.build_failed")
                    .hint("read the build log, fix any network, registry or disk problem it names and retry")
                    .next("lunar container build")
                    .next("lunar container status"),
            )
            },
        ));
    }
    Ok(BuiltImage {
        reference: spec.reference.clone(),
        containerfile_sha256: content::hex(&Sha256::digest(bytes)),
        driver: podman.active_driver()?,
        image_bytes: podman.image_size(&spec.reference)?,
        storage_bytes: content::dir_size(&podman.root_dir()),
        seconds: executed.seconds,
        log: log.display().to_string(),
        storage: podman.storage_dir().display().to_string(),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerStatus {
    pub engine: String,
    pub version: Option<String>,
    pub configured_driver: String,
    pub active_driver: Option<String>,
    pub storage: String,
    pub image: String,
    pub image_present: bool,
    pub image_bytes: Option<u64>,
    pub storage_bytes: u64,
    pub ready: bool,
    pub error: Option<String>,
}

pub fn status(podman: &Podman, spec: &ImageSpec, engine: Engine) -> Result<ContainerStatus> {
    let mut status = ContainerStatus {
        engine: PODMAN.to_string(),
        version: None,
        configured_driver: podman.driver().as_str().to_string(),
        active_driver: None,
        storage: podman.storage_dir().display().to_string(),
        image: spec.reference.clone(),
        image_present: false,
        image_bytes: None,
        storage_bytes: content::dir_size(&podman.root_dir()),
        ready: false,
        error: None,
    };
    let Some(version) = resolve_engine(engine)? else {
        status.error = Some("podman is not available in PATH".to_string());
        return Ok(status);
    };
    status.version = Some(version);
    podman.prepare()?;
    match podman.active_driver() {
        Ok(driver) => status.active_driver = Some(driver),
        Err(err) => {
            status.error = Some(format!("{err:#}"));
            return Ok(status);
        }
    }
    match podman.image_exists(&spec.reference) {
        Ok(true) => {
            status.image_present = true;
            status.image_bytes = podman.image_size(&spec.reference).ok();
            status.ready = true;
        }
        Ok(false) => {}
        Err(err) => status.error = Some(format!("{err:#}")),
    }
    status.storage_bytes = content::dir_size(&podman.root_dir());
    Ok(status)
}
