// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build::kconfig;
use crate::config::Flavor;
use crate::device::modules::{self, MODULE_SUFFIX};
use crate::image::bootimg::{self, BOOT_MAGIC, BootInfo, VENDOR_BOOT_MAGIC};
use crate::image::fdt;
use crate::image::rootfs::{self, FsKind};
use crate::infra::error::ConfigError;
use crate::infra::home::{self, Home};
use crate::infra::runner::{Runner, RunnerKind};
use crate::infra::utc::UtcTime;
use crate::kmi::kernelinfo;
use crate::source::content;

pub const MODULES_DIR: &str = "modules";
pub const META_FILE: &str = "meta.toml";
pub const STOCK_CONFIG_FILE: &str = "stock.config";
const STAGING_DIR: &str = "tmp/modules-extract";
const LOG_DIR: &str = "logs";
const FLATTEN_DIR: &str = "flatten";
const LIB_MODULES: &str = "lib/modules";
const LIST_PREFIX: &str = "modules.";
const BINARY_INDEX_SUFFIX: &str = ".bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Partition {
    Boot,
    VendorBoot,
    VendorDlkm,
    SystemDlkm,
    Dtbo,
}

impl Partition {
    pub const ALL: [Partition; 5] = [
        Partition::Boot,
        Partition::VendorBoot,
        Partition::VendorDlkm,
        Partition::SystemDlkm,
        Partition::Dtbo,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Partition::Boot => "boot",
            Partition::VendorBoot => "vendor_boot",
            Partition::VendorDlkm => "vendor_dlkm",
            Partition::SystemDlkm => "system_dlkm",
            Partition::Dtbo => "dtbo",
        }
    }

    /// Whether the partition holds modules (boot and dtbo only describe the stock kernel)
    pub fn has_modules(self) -> bool {
        !matches!(self, Partition::Boot | Partition::Dtbo)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }

    fn from_file_stem(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy();
        let stem = name.split('.').next().unwrap_or(&name);
        Self::ALL
            .into_iter()
            .filter(|p| p.has_modules())
            .find(|p| stem.starts_with(p.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub partition: Option<Partition>,
    pub path: PathBuf,
}

impl Input {
    pub fn parse(arg: &str) -> Self {
        if !Path::new(arg).exists()
            && let Some((name, path)) = arg.split_once('=')
            && let Some(partition) = Partition::from_name(name)
        {
            return Self {
                partition: Some(partition),
                path: PathBuf::from(path),
            };
        }
        Self {
            partition: None,
            path: PathBuf::from(arg),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    BootImage,
    VendorBootImage,
    DtboImage,
    Filesystem(FsKind),
    Directory,
}

impl SourceKind {
    fn as_str(self) -> &'static str {
        match self {
            SourceKind::BootImage => "boot-image",
            SourceKind::VendorBootImage => "vendor-boot-image",
            SourceKind::DtboImage => "dtbo-image",
            SourceKind::Filesystem(kind) => kind.as_str(),
            SourceKind::Directory => "directory",
        }
    }
}

#[derive(Debug, Clone)]
struct Source {
    partition: Partition,
    kind: SourceKind,
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMeta {
    pub role: String,
    pub kind: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtaSourceMeta {
    pub url: String,
    pub file: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityHints {
    pub file_name_firmware: Option<String>,
    pub metadata_device: Option<String>,
    pub metadata_firmware: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildProps {
    pub device: Option<String>,
    pub version: Option<String>,
    /// The `ro.<partition>.build.fingerprint` property and its value
    pub fingerprint: Option<(String, String)>,
}

pub fn parse_build_props(text: &str) -> BuildProps {
    let mut props = BuildProps::default();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if value.is_empty() {
            continue;
        }
        if props.version.is_none()
            && key.starts_with("ro.")
            && key.ends_with("_dlkm.build.version.incremental")
        {
            props.version = Some(value.to_string());
        }
        if props.fingerprint.is_none()
            && key.starts_with("ro.")
            && key.ends_with("_dlkm.build.fingerprint")
        {
            props.fingerprint = Some((key.to_string(), value.to_string()));
        }
        if props.device.is_none() && key.starts_with("ro.product.") && key.ends_with("_dlkm.device")
        {
            props.device = Some(value.to_string());
        }
    }
    props
}

const BUILD_PROP_PATHS: [&str; 2] = ["etc/build.prop", "build.prop"];

fn read_build_props(root: &Path) -> BuildProps {
    BUILD_PROP_PATHS
        .iter()
        .filter_map(|path| fs::read_to_string(root.join(path)).ok())
        .map(|text| parse_build_props(&text))
        .find(|props| {
            props.device.is_some() || props.version.is_some() || props.fingerprint.is_some()
        })
        .unwrap_or_default()
}

struct Identity {
    device: Option<String>,
    device_source: Option<String>,
    firmware: Option<String>,
    firmware_source: Option<String>,
}

fn resolve_identity(request: &ExtractRequest, props: &[BuildProps]) -> Identity {
    let mut identity = Identity {
        device: request.device.map(str::to_string),
        device_source: None,
        firmware: request.firmware.map(str::to_string),
        firmware_source: None,
    };
    let Some(hints) = &request.identity else {
        return identity;
    };
    let prop_device = props.iter().find_map(|p| p.device.clone());
    let prop_version = props.iter().find_map(|p| p.version.clone());
    if identity.device.is_none() {
        let found = [
            (prop_device, "build.prop"),
            (hints.metadata_device.clone(), "ota-metadata"),
        ]
        .into_iter()
        .find_map(|(value, source)| value.map(|v| (v, source)));
        if let Some((value, source)) = found {
            identity.device = Some(value);
            identity.device_source = Some(source.to_string());
        }
    }
    if identity.firmware.is_none() {
        let found = [
            (hints.file_name_firmware.clone(), "ota-filename"),
            (prop_version.clone(), "build.prop"),
            (hints.metadata_firmware.clone(), "ota-metadata"),
        ]
        .into_iter()
        .find_map(|(value, source)| value.map(|v| (v, source)));
        if let Some((value, source)) = found {
            if source == "ota-filename"
                && let Some(other) = prop_version.filter(|v| *v != value)
            {
                crate::infra::progress::note(&format!(
                    "the dlkm build.prop says {other} but the OTA file name says {value}; using {value} (the dlkm partitions can be older than the OTA release)"
                ));
            }
            identity.firmware = Some(value);
            identity.firmware_source = Some(source.to_string());
        }
    }
    identity
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMeta {
    pub modules: usize,
    pub load_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_releases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatten_modules: Option<usize>,
    pub module_sha256: BTreeMap<String, String>,
    pub list_sha256: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockKernelMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_options: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_sha256: Option<String>,
}

/// The stock kernel command line, as the bootloader assembles it from the image headers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootMeta {
    /// The vendor_boot header command line, then the boot header command line, joined by a space.
    /// Only when both images were read: half of it would read as a complete command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    /// The lines of the vendor_boot bootconfig section (empty for a version 3 vendor_boot, which
    /// has none). Only when vendor_boot was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootconfig: Option<Vec<String>>,
}

/// A summary of the stock device trees: the DTBs of vendor_boot and the overlays of dtbo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtMeta {
    /// The partitions whose trees are all listed: `vendor_boot`, and `dtbo` when dtbo.img was
    /// read or the firmware has none
    #[serde(default)]
    pub sources: Vec<String>,
    /// One record per tree: the vendor_boot DTBs, then the dtbo overlays
    #[serde(default)]
    pub trees: Vec<DtTree>,
}

/// One device tree of the stock firmware.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtTree {
    /// `vendor_boot` (a DTB of its DTB section) or `dtbo` (an overlay)
    pub source: String,
    /// Position in that image: the order of the DTB section, the entry of the dtbo table
    pub index: usize,
    /// The `model` of the root node
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The `compatible` strings of all its nodes, sorted, each once
    #[serde(default)]
    pub compatible: Vec<String>,
}

/// Code of the warning that the device trees could not be read.
pub const DT_UNREADABLE: &str = "moduleset.dt_unreadable";

/// A problem that leaves part of the snapshot out without failing the extraction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtractWarning {
    pub code: &'static str,
    pub message: String,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QemuSkip {
    pub module: String,
    pub reason: String,
    /// `YYYY-MM-DD`: when the entry was last checked against a QEMU run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleSetMeta {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_source: Option<String>,
    pub flavor: String,
    /// The build fingerprint from the system_dlkm (else vendor_dlkm) build.prop
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The property `fingerprint` was read from, such as `ro.system_dlkm.build.fingerprint`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kmi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock_kernel: Option<StockKernelMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<BootMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dt: Option<DtMeta>,
    pub extracted_at: String,
    pub tool_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ota: Option<OtaSourceMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qemu_skip: Vec<QemuSkip>,
    pub sources: Vec<SourceMeta>,
    pub partitions: BTreeMap<String, PartitionMeta>,
}

pub fn qemu_skip_key(module: &str) -> String {
    modules::module_name(module)
}

fn valid_skip_module(module: &str) -> bool {
    !module.is_empty()
        && !module.ends_with(MODULE_SUFFIX)
        && module
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
}

impl ModuleSetMeta {
    pub fn to_toml(&self) -> Result<String> {
        let text = toml::to_string(self).context("cannot render meta.toml")?;
        lunar_style::fix(&text).context("cannot lay out meta.toml")
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let meta: Self = toml::from_str(text).context("cannot parse meta.toml")?;
        meta.check_qemu_skip()?;
        Ok(meta)
    }

    pub fn check_qemu_skip(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        for entry in &self.qemu_skip {
            if !valid_skip_module(&entry.module) {
                bail!(
                    "qemu_skip module {:?} must be a module name without .ko (letters, digits, _ - +)",
                    entry.module
                );
            }
            if entry.reason.trim().is_empty() {
                bail!("the qemu_skip of {} needs a reason", entry.module);
            }
            if let Some(reviewed) = &entry.reviewed
                && let Err(err) = reviewed.parse::<crate::source::version::Date>()
            {
                bail!("the qemu_skip of {}: reviewed: {err}", entry.module);
            }
            if !seen.insert(qemu_skip_key(&entry.module)) {
                bail!("qemu_skip lists {} twice", entry.module);
            }
        }
        Ok(())
    }

    pub fn add_qemu_skip(&mut self, module: &str, reason: &str) -> Result<()> {
        let key = qemu_skip_key(module);
        let entry = QemuSkip {
            module: module.to_string(),
            reason: reason.to_string(),
            reviewed: None,
        };
        match self
            .qemu_skip
            .iter_mut()
            .find(|e| qemu_skip_key(&e.module) == key)
        {
            Some(existing) => *existing = entry,
            None => self.qemu_skip.push(entry),
        }
        let result = self.check_qemu_skip();
        if result.is_err() {
            self.qemu_skip.retain(|e| e.module != module);
        }
        result
    }

    pub fn remove_qemu_skip(&mut self, module: &str) -> bool {
        let key = qemu_skip_key(module);
        let before = self.qemu_skip.len();
        self.qemu_skip.retain(|e| qemu_skip_key(&e.module) != key);
        self.qemu_skip.len() != before
    }

    pub fn module_count(&self) -> usize {
        self.partitions.values().map(|p| p.modules).sum()
    }
}

#[derive(Debug, Clone, Default)]
struct Collected {
    files: BTreeMap<String, Vec<u8>>,
    release: Option<String>,
    other_releases: Vec<String>,
    flatten_modules: Option<usize>,
}

fn is_list_file(name: &str) -> bool {
    (name.starts_with(LIST_PREFIX) || name == modules::SYSTEM_BLOCKLIST_FILE)
        && !name.ends_with(BINARY_INDEX_SUFFIX)
}

fn add_file(files: &mut BTreeMap<String, Vec<u8>>, name: String, data: Vec<u8>) -> Result<()> {
    match files.get(&name) {
        Some(existing) if *existing != data => {
            bail!("two different files named {name} found; module files must have unique names")
        }
        _ => {
            files.insert(name, data);
            Ok(())
        }
    }
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("cannot read {}", dir.display()))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn collect_modules(dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in read_dir_sorted(dir)? {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_modules(&path, files)?;
        } else if file_type.is_file() && name.ends_with(MODULE_SUFFIX) {
            let data =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            add_file(files, name, data)?;
        }
    }
    Ok(())
}

fn collect_lists(dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in read_dir_sorted(dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_file() && is_list_file(&name) {
            let path = entry.path();
            let data =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            add_file(files, name, data)?;
        }
    }
    Ok(())
}

fn count_modules(dir: &Path) -> Result<usize> {
    let mut files = BTreeMap::new();
    collect_modules(dir, &mut files)?;
    Ok(files.len())
}

fn modules_dir(root: &Path) -> PathBuf {
    let nested = root.join(LIB_MODULES);
    if nested.is_dir() {
        nested
    } else {
        root.to_path_buf()
    }
}

fn collect_partition(root: &Path) -> Result<Collected> {
    let dir = modules_dir(root);
    let mut collected = Collected::default();
    collect_modules(&dir, &mut collected.files)?;
    collect_lists(&dir, &mut collected.files)?;
    Ok(collected)
}

struct SystemSelection<'a> {
    boot_release: Option<&'a str>,
    requested: Option<&'a str>,
}

fn collect_system_dlkm(root: &Path, selection: &SystemSelection) -> Result<Collected> {
    let dir = modules_dir(root);
    let mut releases = Vec::new();
    let mut flatten_dirs = vec![root.join(FLATTEN_DIR).join(LIB_MODULES)];
    for entry in read_dir_sorted(&dir)? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == FLATTEN_DIR {
            flatten_dirs.push(entry.path());
        } else {
            releases.push(name);
        }
    }
    let flatten_modules = flatten_dirs
        .iter()
        .find(|dir| dir.is_dir())
        .map(|dir| count_modules(dir))
        .transpose()?;
    let mut collected = Collected {
        flatten_modules,
        ..Collected::default()
    };
    let has_direct_modules = read_dir_sorted(&dir)?
        .iter()
        .any(|e| e.file_name().to_string_lossy().ends_with(MODULE_SUFFIX));
    if has_direct_modules || releases.is_empty() {
        collect_modules(&dir, &mut collected.files)?;
        collect_lists(&dir, &mut collected.files)?;
        return Ok(collected);
    }
    let chosen = match (selection.requested, selection.boot_release) {
        (Some(requested), _) => {
            if !releases.iter().any(|r| r == requested) {
                bail!(
                    "system_dlkm has no version directory {requested}; found: {}",
                    releases.join(", ")
                );
            }
            requested.to_string()
        }
        (None, _) if releases.len() == 1 => releases[0].clone(),
        (None, Some(boot)) => match releases.iter().find(|r| r.as_str() == boot) {
            Some(release) => release.clone(),
            None => {
                return Err(ConfigError::new(format!(
                    "none of the system_dlkm version directories ({}) matches the boot image kernel {boot}; choose one with --system-dlkm-release",
                    releases.join(", ")
                ))
                .into());
            }
        },
        (None, None) => {
            return Err(ConfigError::new(format!(
                "system_dlkm has several version directories ({}) and there is no boot image to choose by; pass boot.img too or use --system-dlkm-release",
                releases.join(", ")
            ))
            .into());
        }
    };
    let chosen_dir = dir.join(&chosen);
    collect_modules(&chosen_dir, &mut collected.files)?;
    collect_lists(&chosen_dir, &mut collected.files)?;
    collected.other_releases = releases.into_iter().filter(|r| *r != chosen).collect();
    collected.release = Some(chosen);
    Ok(collected)
}

pub(crate) fn sha256(data: &[u8]) -> String {
    content::hex(&Sha256::digest(data))
}

fn load_lines(files: &BTreeMap<String, Vec<u8>>) -> usize {
    files
        .get(modules::LOAD_FILE)
        .map(|data| modules::parse_load(&String::from_utf8_lossy(data)).len())
        .unwrap_or(0)
}

fn partition_meta(collected: &Collected) -> PartitionMeta {
    let mut module_sha256 = BTreeMap::new();
    let mut list_sha256 = BTreeMap::new();
    for (name, data) in &collected.files {
        if name.ends_with(MODULE_SUFFIX) {
            module_sha256.insert(name.clone(), sha256(data));
        } else {
            list_sha256.insert(name.clone(), sha256(data));
        }
    }
    PartitionMeta {
        modules: module_sha256.len(),
        load_lines: load_lines(&collected.files),
        release: collected.release.clone(),
        other_releases: collected.other_releases.clone(),
        flatten_modules: collected.flatten_modules,
        module_sha256,
        list_sha256,
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn read_head(path: &Path) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    fs::File::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .take(rootfs::PROBE_SIZE as u64)
        .read_to_end(&mut head)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(head)
}

fn classify(input: &Input) -> Result<Vec<Source>> {
    let path = &input.path;
    let metadata =
        fs::metadata(path).with_context(|| format!("cannot access {}", path.display()))?;
    if metadata.is_dir() {
        if let Some(partition) = input.partition {
            if !partition.has_modules() {
                bail!(
                    "{} is a directory; {} needs an image file",
                    path.display(),
                    partition.as_str()
                );
            }
            return Ok(vec![Source {
                partition,
                kind: SourceKind::Directory,
                path: path.clone(),
            }]);
        }
        let nested: Vec<Source> = Partition::ALL
            .into_iter()
            .filter(|p| p.has_modules())
            .filter(|p| path.join(p.as_str()).is_dir())
            .map(|p| Source {
                partition: p,
                kind: SourceKind::Directory,
                path: path.join(p.as_str()),
            })
            .collect();
        if !nested.is_empty() {
            return Ok(nested);
        }
        let by_name = path
            .file_name()
            .map(Path::new)
            .and_then(Partition::from_file_stem);
        return match by_name {
            Some(partition) => Ok(vec![Source {
                partition,
                kind: SourceKind::Directory,
                path: path.clone(),
            }]),
            None => Err(ConfigError::new(format!(
                "cannot tell which partition the directory {} is; name it vendor_boot, vendor_dlkm or system_dlkm, or pass <partition>={}",
                path.display(),
                path.display()
            ))
            .into()),
        };
    }
    let head = read_head(path)?;
    let (kind, implied) = if head.starts_with(BOOT_MAGIC) {
        (SourceKind::BootImage, Some(Partition::Boot))
    } else if head.starts_with(VENDOR_BOOT_MAGIC) {
        (SourceKind::VendorBootImage, Some(Partition::VendorBoot))
    } else if head.starts_with(&fdt::DT_TABLE_MAGIC.to_be_bytes()) {
        (SourceKind::DtboImage, Some(Partition::Dtbo))
    } else {
        match rootfs::detect(&head).with_context(|| format!("{}", path.display()))? {
            Some(fs_kind) => (SourceKind::Filesystem(fs_kind), None),
            None => bail!(
                "{} is not a boot image, a vendor boot image, a dtbo image, an erofs or ext4 image, or a directory",
                path.display()
            ),
        }
    };
    let partition = match (input.partition, implied) {
        (Some(wanted), Some(actual)) if wanted != actual => bail!(
            "{} was given as {} but it is a {}",
            path.display(),
            wanted.as_str(),
            actual.as_str()
        ),
        (Some(wanted), None)
            if matches!(
                wanted,
                Partition::Boot | Partition::VendorBoot | Partition::Dtbo
            ) =>
        {
            bail!(
                "{} was given as {} but it is an {} image",
                path.display(),
                wanted.as_str(),
                kind.as_str()
            )
        }
        (Some(wanted), _) => wanted,
        (None, Some(actual)) => actual,
        (None, None) => Partition::from_file_stem(path).ok_or_else(|| {
            ConfigError::new(format!(
                "cannot tell which partition {} is from its file name; pass vendor_dlkm={} or system_dlkm={}",
                path.display(),
                path.display(),
                path.display()
            ))
        })?,
    };
    Ok(vec![Source {
        partition,
        kind,
        path: path.clone(),
    }])
}

pub struct ExtractRequest<'a> {
    pub inputs: &'a [String],
    pub name: &'a str,
    pub device: Option<&'a str>,
    pub firmware: Option<&'a str>,
    pub flavor: Flavor,
    pub system_dlkm_release: Option<&'a str>,
    pub force: bool,
    pub ota: Option<OtaSourceMeta>,
    pub identity: Option<IdentityHints>,
    /// Partitions the firmware is known not to have (an OTA package without them)
    pub absent: &'a [Partition],
}

#[derive(Debug, Clone)]
pub struct ExtractOutcome {
    pub meta: ModuleSetMeta,
    pub dir: PathBuf,
    pub runner: Option<RunnerKind>,
    pub boot: Option<BootInfo>,
    pub warnings: Vec<ExtractWarning>,
}

pub fn module_set_dir(home: &Home, name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        return Err(ConfigError::new(format!(
            "invalid module set name {name:?}; use letters, digits, '.', '_' and '-', not starting with '.'"
        ))
        .with_code("cli.argument_invalid")
        .with_hint("choose a module set name using the supported characters")
        .with_next("lunar modules list")
        .into());
    }
    home.join(format!("{MODULES_DIR}/{name}"))
}

pub fn extract(
    home: &Home,
    request: &ExtractRequest,
    runner: &mut dyn FnMut() -> Result<Runner>,
) -> Result<ExtractOutcome> {
    let target = module_set_dir(home, request.name)?;
    if request.inputs.is_empty() {
        return Err(ConfigError::new("pass at least one image or directory").into());
    }
    if target.exists() && !request.force {
        return Err(ConfigError::new(format!(
            "module set {} already exists at {}; pass --force to replace it",
            request.name,
            target.display()
        ))
        .into());
    }
    let mut sources: Vec<Source> = Vec::new();
    for arg in request.inputs {
        for source in classify(&Input::parse(arg))? {
            if let Some(previous) = sources.iter().find(|s| s.partition == source.partition) {
                return Err(ConfigError::new(format!(
                    "{} is given twice: {} and {}",
                    source.partition.as_str(),
                    previous.path.display(),
                    source.path.display()
                ))
                .into());
            }
            sources.push(source);
        }
    }
    sources.sort_by_key(|s| s.partition);
    if !sources.iter().any(|s| s.partition.has_modules()) {
        return Err(ConfigError::new(
            "no module source given; pass vendor_boot.img, vendor_dlkm.img or system_dlkm.img (or directories)",
        )
        .into());
    }
    let staging = home.join(format!("{STAGING_DIR}-{}", std::process::id()))?;
    home::remove_tree(&staging)?;
    fs::create_dir_all(&staging).with_context(|| format!("cannot create {}", staging.display()))?;
    let result = extract_sources(home, request, &sources, &staging, &target, runner);
    let _ = home::remove_tree(&staging);
    result
}

fn collect_root(
    partition: Partition,
    root: &Path,
    selection: &SystemSelection,
) -> Result<Collected> {
    if partition == Partition::SystemDlkm {
        collect_system_dlkm(root, selection)
    } else {
        collect_partition(root)
    }
}

fn extract_sources(
    home: &Home,
    request: &ExtractRequest,
    sources: &[Source],
    staging: &Path,
    target: &Path,
    runner: &mut dyn FnMut() -> Result<Runner>,
) -> Result<ExtractOutcome> {
    let mut source_meta = Vec::new();
    let mut boot: Option<BootInfo> = None;
    let mut stock_banner: Option<String> = None;
    let mut stock_config: Option<String> = None;
    let mut collected: BTreeMap<Partition, Collected> = BTreeMap::new();
    let mut build_props: Vec<BuildProps> = Vec::new();
    let mut fingerprints: BTreeMap<Partition, (String, String)> = BTreeMap::new();
    let mut boot_cmdline: Option<String> = None;
    let mut vendor_boot_header: Option<(String, String)> = None;
    // one summary for the vendor_boot trees, then the dtbo overlays (sources come in that order)
    let mut dt_summary = fdt::Summary::default();
    let mut vendor_trees: Option<usize> = None;
    let mut dtbo_read = false;
    let mut warnings: Vec<ExtractWarning> = Vec::new();
    let from_ota = request.ota.is_some();
    let mut dt_unreadable = |label: &str, dtbo: bool, err: anyhow::Error| {
        let what = if dtbo { "overlays" } else { "DTB section" };
        let hint = match (dtbo, from_ota) {
            (false, _) => {
                "the modules are extracted as usual; the vendor_boot DTB section has a layout lunar cannot read, so report it with the image"
            }
            (true, false) => {
                "the modules are extracted as usual; extracting again without dtbo.img gives a [dt] with the model only, so rather report the dtbo layout"
            }
            (true, true) => {
                "the modules are extracted as usual; the dtbo of an OTA package cannot be left out, so report its layout"
            }
        };
        let warning = ExtractWarning {
            code: DT_UNREADABLE,
            message: format!(
                "cannot read the {what} of {label}, so meta.toml gets no [dt]: {err:#}"
            ),
            hint: hint.to_string(),
        };
        crate::infra::progress::line(&format!("warning[{}]: {}", warning.code, warning.message));
        crate::infra::progress::line(&format!("hint: {}", warning.hint));
        warnings.push(warning);
    };
    let mut active_runner: Option<Runner> = None;
    let mut used_runner: Option<RunnerKind> = None;
    for source in sources {
        let label = source.path.display().to_string();
        crate::infra::progress::status(
            crate::infra::progress::Verb::Checking,
            &format!("{label} as {}", source.partition.as_str()),
        );
        source_meta.push(SourceMeta {
            role: source.partition.as_str().to_string(),
            kind: source.kind.as_str().to_string(),
            file: source
                .path
                .file_name()
                .map_or_else(|| label.clone(), |n| n.to_string_lossy().into_owned()),
            sha256: match source.kind {
                SourceKind::Directory => None,
                _ => Some(content::sha256_file(&source.path)?),
            },
        });
        let read = || fs::read(&source.path).with_context(|| format!("cannot read {label}"));
        match source.kind {
            SourceKind::BootImage => {
                let data = read()?;
                boot = Some(
                    bootimg::parse_boot(&data).with_context(|| format!("cannot read {label}"))?,
                );
                boot_cmdline = Some(
                    bootimg::boot_cmdline(&data).with_context(|| format!("cannot read {label}"))?,
                );
                let (_, _, kernel) =
                    bootimg::boot_kernel(&data).with_context(|| format!("cannot read {label}"))?;
                stock_banner = kernelinfo::banner(&kernel);
                stock_config = kernelinfo::extract_config(&kernel);
            }
            SourceKind::VendorBootImage => {
                let vendor = bootimg::parse_vendor_boot(&read()?)
                    .with_context(|| format!("cannot read {label}"))?;
                match dt_summary.add_section(&vendor.dtb) {
                    Ok(()) => vendor_trees = Some(dt_summary.trees.len()),
                    Err(err) => dt_unreadable(&label, false, err),
                }
                vendor_boot_header = Some((vendor.cmdline.clone(), vendor.bootconfig.clone()));
                let kernel =
                    boot.as_ref()
                        .and_then(|b| b.kernel_release.as_deref())
                        .map(|release| bootimg::ModuleKernel {
                            release,
                            page_suffix: bootimg::page_size_suffix(
                                stock_config.as_deref(),
                                release,
                            ),
                        });
                let selected = bootimg::vendor_modules(&vendor, kernel)
                    .with_context(|| format!("cannot read modules from {label}"))?;
                if !selected.skipped.is_empty() {
                    crate::infra::progress::status(
                        crate::infra::progress::Verb::Skipped,
                        &format!(
                            "{label} module directories {} (not for this kernel)",
                            selected.skipped.join(", ")
                        ),
                    );
                }
                collected.insert(
                    source.partition,
                    Collected {
                        files: selected.files,
                        release: selected.dir,
                        other_releases: selected.skipped,
                        ..Collected::default()
                    },
                );
            }
            SourceKind::DtboImage => match dt_summary.add_dtbo(&read()?) {
                Ok(()) => dtbo_read = true,
                Err(err) => dt_unreadable(&label, true, err),
            },
            SourceKind::Filesystem(_) | SourceKind::Directory => {
                let selection = SystemSelection {
                    boot_release: boot.as_ref().and_then(|b| b.kernel_release.as_deref()),
                    requested: request.system_dlkm_release,
                };
                let root = match source.kind {
                    SourceKind::Filesystem(kind) => {
                        if active_runner.is_none() {
                            active_runner = Some(runner()?);
                        }
                        let runner = active_runner.as_ref().expect("runner was just selected");
                        used_runner = Some(runner.kind());
                        let out = staging.join(source.partition.as_str());
                        let log = home.join(format!(
                            "{LOG_DIR}/modules-unpack-{}.log",
                            source.partition.as_str()
                        ))?;
                        crate::infra::progress::step(
                            crate::infra::progress::Verb::Staging,
                            &format!(
                                "{label} with {} in the {} runner",
                                kind.tool(),
                                runner.kind().as_str()
                            ),
                            |_| rootfs::unpack(runner, kind, &source.path, &out, &log),
                        )?;
                        out
                    }
                    _ => source.path.clone(),
                };
                let props = read_build_props(&root);
                if let Some(fingerprint) = &props.fingerprint {
                    fingerprints.insert(source.partition, fingerprint.clone());
                }
                build_props.push(props);
                collected.insert(
                    source.partition,
                    collect_root(source.partition, &root, &selection)
                        .with_context(|| format!("cannot read modules from {label}"))?,
                );
            }
        }
    }
    let mut partitions = BTreeMap::new();
    for (partition, files) in &collected {
        let meta = partition_meta(files);
        if meta.modules == 0 {
            bail!("no .ko modules found in {}", partition.as_str());
        }
        partitions.insert(partition.as_str().to_string(), meta);
    }
    let release = boot.as_ref().and_then(|b| b.kernel_release.clone());
    let stock_kernel =
        (stock_banner.is_some() || stock_config.is_some()).then(|| StockKernelMeta {
            banner: stock_banner,
            config_options: stock_config
                .as_deref()
                .map(|text| kconfig::parse_config(text).len()),
            config_sha256: stock_config.as_deref().map(|text| sha256(text.as_bytes())),
        });
    let identity = resolve_identity(request, &build_props);
    let (fingerprint_source, fingerprint) = [Partition::SystemDlkm, Partition::VendorDlkm]
        .iter()
        .find_map(|p| fingerprints.get(p).cloned())
        .unzip();
    let boot_meta = stock_boot_meta(boot_cmdline, vendor_boot_header);
    let dt = if warnings.iter().any(|w| w.code == DT_UNREADABLE) {
        None
    } else {
        stock_dt_meta(
            dt_summary,
            vendor_trees,
            dtbo_read || request.absent.contains(&Partition::Dtbo),
        )
    };
    let meta = ModuleSetMeta {
        name: request.name.to_string(),
        device: identity.device,
        firmware: identity.firmware,
        device_source: identity.device_source,
        firmware_source: identity.firmware_source,
        flavor: request.flavor.as_str().to_string(),
        fingerprint,
        fingerprint_source,
        kmi: boot
            .as_ref()
            .and_then(|b| b.kmi.as_ref())
            .map(bootimg::Kmi::label),
        kernel_release: release,
        stock_kernel,
        boot: boot_meta,
        dt,
        extracted_at: UtcTime::now().iso(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        ota: request.ota.clone(),
        qemu_skip: Vec::new(),
        sources: source_meta,
        partitions,
    };
    let part = home.join(format!(
        "{MODULES_DIR}/.{}.partial-{}",
        request.name,
        std::process::id()
    ))?;
    home::remove_tree(&part)?;
    let written = write_module_set(&part, &collected, &meta, stock_config.as_deref());
    if let Err(err) = written {
        let _ = home::remove_tree(&part);
        return Err(err);
    }
    home::remove_tree(target)?;
    fs::rename(&part, target)
        .with_context(|| format!("cannot move {} to {}", part.display(), target.display()))?;
    Ok(ExtractOutcome {
        meta,
        dir: target.to_path_buf(),
        runner: used_runner,
        boot,
        warnings,
    })
}

/// The bootloader passes the vendor_boot command line first, then the boot one. A part whose
/// image was not given is left out rather than written as empty.
fn stock_boot_meta(boot: Option<String>, vendor: Option<(String, String)>) -> Option<BootMeta> {
    let cmdline = match (&vendor, boot) {
        (Some((vendor_cmdline, _)), Some(boot)) => Some(
            [vendor_cmdline.as_str(), boot.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    };
    let bootconfig = vendor.map(|(_, text)| {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    });
    (cmdline.is_some() || bootconfig.is_some()).then_some(BootMeta {
        cmdline,
        bootconfig,
    })
}

/// Needs the vendor_boot DTBs, the base the overlays apply to; an empty DTB section means the
/// trees are kept elsewhere, so it gives no data either. The first `vendor_trees` trees of the
/// summary are vendor_boot's, the rest dtbo's. `dtbo` is listed among the sources only when its
/// overlays are known: dtbo.img was read, or the firmware has none.
fn stock_dt_meta(
    summary: fdt::Summary,
    vendor_trees: Option<usize>,
    overlays_known: bool,
) -> Option<DtMeta> {
    let vendor_trees = vendor_trees.filter(|trees| *trees > 0)?;
    let mut sources = vec![Partition::VendorBoot.as_str().to_string()];
    if overlays_known {
        sources.push(Partition::Dtbo.as_str().to_string());
    }
    let trees = summary
        .trees
        .into_iter()
        .enumerate()
        .map(|(position, tree)| DtTree {
            source: if position < vendor_trees {
                Partition::VendorBoot
            } else {
                Partition::Dtbo
            }
            .as_str()
            .to_string(),
            index: tree.index,
            model: tree.model,
            compatible: tree.compatible.into_iter().collect(),
        })
        .collect();
    Some(DtMeta { sources, trees })
}

fn write_module_set(
    dir: &Path,
    collected: &BTreeMap<Partition, Collected>,
    meta: &ModuleSetMeta,
    stock_config: Option<&str>,
) -> Result<()> {
    for (partition, files) in collected {
        let sub = dir.join(partition.as_str());
        fs::create_dir_all(&sub).with_context(|| format!("cannot create {}", sub.display()))?;
        for (name, data) in &files.files {
            let path = sub.join(name);
            fs::write(&path, data).with_context(|| format!("cannot write {}", path.display()))?;
        }
    }
    if let Some(text) = stock_config {
        let path = dir.join(STOCK_CONFIG_FILE);
        fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
    }
    let path = dir.join(META_FILE);
    fs::write(&path, meta.to_toml()?).with_context(|| format!("cannot write {}", path.display()))
}

pub fn save_meta(home: &Home, meta: &ModuleSetMeta) -> Result<()> {
    meta.check_qemu_skip()?;
    let path = module_set_dir(home, &meta.name)?.join(META_FILE);
    fs::write(&path, meta.to_toml()?).with_context(|| format!("cannot write {}", path.display()))
}

pub fn load(home: &Home, name: &str) -> Result<ModuleSetMeta> {
    let dir = module_set_dir(home, name)?;
    let path = dir.join(META_FILE);
    let text = fs::read_to_string(&path).map_err(|err| {
        ConfigError::new(format!(
            "cannot read module set {name} ({}): {err}",
            path.display()
        ))
        .with_code("moduleset.not_found")
        .with_hint("choose an installed module set or import its archive")
        .with_next("lunar modules list")
    })?;
    ModuleSetMeta::from_toml(&text).with_context(|| format!("cannot parse {}", path.display()))
}

pub fn list(home: &Home) -> Result<Vec<ModuleSetMeta>> {
    let dir = home.join(MODULES_DIR)?;
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut sets = Vec::new();
    for entry in read_dir_sorted(&dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.path().join(META_FILE).is_file() {
            continue;
        }
        sets.push(load(home, &name)?);
    }
    Ok(sets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::bootimg::synth;
    use crate::image::compress::gzip;
    use crate::image::cpio;
    use crate::image::lz4::encode_legacy;

    const RELEASE: &str = "6.1.138-android14-11-g965475777129-mi";
    const GOOGLE: &str = "6.1.138-android14-11-g0c3d559bcd85-ab14529422";

    fn scratch(name: &str) -> (Home, PathBuf) {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/moduleset")
            .join(name);
        let _ = home::remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        (Home::new(dir.join("home")), dir.join("inputs"))
    }

    fn write(path: &Path, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn images(dir: &Path) -> (PathBuf, PathBuf) {
        let boot = dir.join("boot.img");
        let mut kernel = synth::kernel_image(RELEASE);
        kernel.extend(b"IKCFG_ST");
        kernel.extend(gzip(
            b"CONFIG_A=y\n# CONFIG_B is not set\nCONFIG_XIAOMI_X=y\n",
        ));
        kernel.extend(b"IKCFG_ED");
        write(&boot, &synth::boot_v4(&gzip(&kernel)));
        let ramdisk = cpio::newc(&[
            ("lib/modules/one.ko", synth::FILE, b"ONE"),
            ("lib/modules/two.ko", synth::FILE, b"TWO"),
            (
                "lib/modules/modules.load",
                synth::FILE,
                b"# c\none.ko\ntwo.ko\n",
            ),
        ]);
        let vendor_boot = dir.join("vendor_boot.img");
        write(
            &vendor_boot,
            &synth::vendor_boot_v4(&[(1, "", encode_legacy(&ramdisk, 50))]),
        );
        (boot, vendor_boot)
    }

    fn system_dlkm(root: &Path) {
        for (release, tag) in [(GOOGLE, "G"), (RELEASE, "M")] {
            let dir = root.join("lib/modules").join(release);
            write(&dir.join("kernel/net/a.ko"), format!("a-{tag}").as_bytes());
            write(&dir.join("kernel/mm/b.ko"), format!("b-{tag}").as_bytes());
            write(
                &dir.join("modules.load"),
                b"kernel/net/a.ko\nkernel/mm/b.ko\n",
            );
            write(&dir.join("modules.dep.bin"), b"skip");
        }
        write(&root.join("flatten/lib/modules/a.ko"), b"a-M");
        write(&root.join("flatten/lib/modules/b.ko"), b"b-M");
    }

    fn request<'a>(inputs: &'a [String], name: &'a str) -> ExtractRequest<'a> {
        ExtractRequest {
            inputs,
            name,
            device: Some("aurora"),
            firmware: Some("OS3"),
            flavor: Flavor::Gki,
            system_dlkm_release: None,
            force: false,
            ota: None,
            identity: None,
            absent: &[],
        }
    }

    fn no_runner() -> Result<Runner> {
        bail!("the runner must not be needed")
    }

    fn run(home: &Home, inputs: &[String], name: &str) -> Result<ExtractOutcome> {
        extract(home, &request(inputs, name), &mut no_runner)
    }

    fn args(paths: &[&Path]) -> Vec<String> {
        paths.iter().map(|p| p.display().to_string()).collect()
    }

    #[test]
    fn vendor_boot_page_size_fragments_follow_the_boot_kernel() {
        // madrid layout: a platform ramdisk with flat 4K modules and a later "16K" ramdisk with
        // the same names in lib/modules/<release>_16k/
        let (home, inputs) = scratch("pages");
        let release = "6.18.21-android17-5-g1d099fcb35e0-ab1-4k";
        let sixteen = "6.18.21-android17-5-gacf29465d193-mi-16k_16k";
        let boot = inputs.join("boot.img");
        let mut kernel = synth::kernel_image(release);
        kernel.extend(b"IKCFG_ST");
        kernel.extend(gzip(b"CONFIG_ARM64_4K_PAGES=y\n"));
        kernel.extend(b"IKCFG_ED");
        write(&boot, &synth::boot_v4(&gzip(&kernel)));
        let four = cpio::newc(&[
            ("lib/modules/one.ko", synth::FILE, b"ONE-4K"),
            ("lib/modules/modules.load", synth::FILE, b"one.ko\n"),
        ]);
        let one = format!("lib/modules/{sixteen}/one.ko");
        let load = format!("lib/modules/{sixteen}/modules.load");
        let sixteen_k = cpio::newc(&[
            (one.as_str(), synth::FILE, b"ONE-16K"),
            (load.as_str(), synth::FILE, b"one.ko\n"),
        ]);
        let vendor_boot = inputs.join("vendor_boot.img");
        write(
            &vendor_boot,
            &synth::vendor_boot_v4(&[
                (1, "", encode_legacy(&four, 50)),
                (2, "recovery", cpio::newc(&[])),
                (0, "16K", encode_legacy(&sixteen_k, 50)),
            ]),
        );
        let outcome = run(&home, &args(&[&boot, &vendor_boot]), "pages").unwrap();
        let vb = &outcome.meta.partitions["vendor_boot"];
        assert_eq!(vb.modules, 1);
        assert_eq!(vb.module_sha256["one.ko"], sha256(b"ONE-4K"));
        assert_eq!(vb.release, None);
        assert_eq!(vb.other_releases, [sixteen]);
        assert_eq!(
            fs::read(outcome.dir.join("vendor_boot/one.ko")).unwrap(),
            b"ONE-4K"
        );
        let err = format!(
            "{:#}",
            run(&home, &args(&[&vendor_boot]), "no-boot").unwrap_err()
        );
        assert!(err.contains("pass the boot image too"), "{err}");
    }

    #[test]
    fn images_and_directories_become_a_module_set() {
        let (home, inputs) = scratch("full");
        let (boot, vendor_boot) = images(&inputs);
        let system = inputs.join("system_dlkm");
        system_dlkm(&system);
        let vendor_dir = inputs.join("dump");
        write(&vendor_dir.join("lib/modules/v.ko"), b"V");
        write(&vendor_dir.join("lib/modules/modules.load"), b"v.ko\n");
        write(
            &vendor_dir.join("lib/modules/system_dlkm.modules.blocklist"),
            b"blocklist zram\n",
        );
        write(
            &vendor_dir.join("lib/modules/modules.audio.ar.blocklist"),
            b"blocklist x\n",
        );
        write(
            &vendor_dir.join("lib/modules/other.blocklist"),
            b"blocklist y\n",
        );
        let vendor_arg = format!("vendor_dlkm={}", vendor_dir.display());
        let mut list = args(&[&boot, &vendor_boot, &system]);
        list.push(vendor_arg);
        let outcome = run(&home, &list, "aurora-test").unwrap();
        let meta = &outcome.meta;
        assert_eq!(meta.kernel_release.as_deref(), Some(RELEASE));
        assert_eq!(meta.kmi.as_deref(), Some("android14-6.1:11"));
        assert_eq!(meta.flavor, "gki");
        assert_eq!(meta.device.as_deref(), Some("aurora"));
        let stock = meta.stock_kernel.as_ref().unwrap();
        assert!(
            stock
                .banner
                .as_deref()
                .unwrap()
                .starts_with(&format!("Linux version {RELEASE} "))
        );
        assert_eq!(stock.config_options, Some(3));
        let saved = fs::read_to_string(outcome.dir.join(STOCK_CONFIG_FILE)).unwrap();
        assert!(saved.contains("CONFIG_XIAOMI_X=y"));
        assert_eq!(
            stock.config_sha256.as_deref(),
            Some(sha256(saved.as_bytes()).as_str())
        );
        assert!(outcome.runner.is_none());
        let roles: Vec<&str> = meta.sources.iter().map(|s| s.role.as_str()).collect();
        assert_eq!(roles, ["boot", "vendor_boot", "vendor_dlkm", "system_dlkm"]);
        assert_eq!(meta.sources[0].kind, "boot-image");
        assert_eq!(
            meta.sources[0].sha256.as_deref(),
            Some(sha256(&fs::read(&boot).unwrap()).as_str())
        );
        assert_eq!(meta.sources[2].sha256, None);

        let vb = &meta.partitions["vendor_boot"];
        assert_eq!((vb.modules, vb.load_lines), (2, 2));
        assert_eq!(vb.module_sha256["one.ko"], sha256(b"ONE"));
        let vd = &meta.partitions["vendor_dlkm"];
        assert_eq!((vd.modules, vd.load_lines), (1, 1));
        let lists: Vec<&str> = vd.list_sha256.keys().map(String::as_str).collect();
        assert_eq!(
            lists,
            [
                "modules.audio.ar.blocklist",
                "modules.load",
                "system_dlkm.modules.blocklist"
            ]
        );
        let sd = &meta.partitions["system_dlkm"];
        assert_eq!(sd.release.as_deref(), Some(RELEASE));
        assert_eq!(sd.other_releases, [GOOGLE]);
        assert_eq!(sd.flatten_modules, Some(2));
        assert_eq!(sd.module_sha256["a.ko"], sha256(b"a-M"));
        assert!(!sd.list_sha256.contains_key("modules.dep.bin"));

        let out = &outcome.dir;
        assert_eq!(fs::read(out.join("vendor_boot/two.ko")).unwrap(), b"TWO");
        assert_eq!(fs::read(out.join("system_dlkm/b.ko")).unwrap(), b"b-M");
        assert!(out.join("system_dlkm/modules.load").is_file());
        assert!(out.join("vendor_dlkm/modules.load").is_file());
        assert_eq!(&load(&home, "aurora-test").unwrap(), meta);
        assert_eq!(list_names(&home), ["aurora-test"]);
    }

    fn list_names(home: &Home) -> Vec<String> {
        list(home).unwrap().into_iter().map(|m| m.name).collect()
    }

    #[test]
    fn existing_sets_need_force_and_results_are_repeatable() {
        let (home, inputs) = scratch("force");
        let (_, vendor_boot) = images(&inputs);
        let list = args(&[&vendor_boot]);
        let first = run(&home, &list, "set").unwrap();
        let err = run(&home, &list, "set").unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        let mut again = request(&list, "set");
        again.force = true;
        let second = extract(&home, &again, &mut no_runner).unwrap();
        let mut a = first.meta.clone();
        let mut b = second.meta.clone();
        a.extracted_at.clear();
        b.extracted_at.clear();
        assert_eq!(a, b);
        assert_eq!(
            first
                .meta
                .to_toml()
                .unwrap()
                .replace(&first.meta.extracted_at, ""),
            second
                .meta
                .to_toml()
                .unwrap()
                .replace(&second.meta.extracted_at, "")
        );
        assert!(list_names(&home).len() == 1);
    }

    const PROP: &str = "ro.product.vendor_dlkm.device=popsicle\nro.product.device_for_attestation=wrong\nro.vendor_dlkm.build.version.incremental=OS4.0.0.43.XPBCN\nro.vendor_dlkm.build.id=X\n";

    #[test]
    fn build_prop_parsing_picks_the_dlkm_keys() {
        let props = parse_build_props(PROP);
        assert_eq!(props.device.as_deref(), Some("popsicle"));
        assert_eq!(props.version.as_deref(), Some("OS4.0.0.43.XPBCN"));
        let props = parse_build_props(
            "ro.system_dlkm.build.version.incremental=V1\nro.product.system_dlkm.device=dev\n# x\nro.product.system_dlkm.device=other\n",
        );
        assert_eq!(props.device.as_deref(), Some("dev"));
        assert_eq!(props.version.as_deref(), Some("V1"));
        assert_eq!(
            parse_build_props("ro.build.version.incremental=A\nfoo\n"),
            BuildProps::default()
        );
    }

    fn identity_run(
        name: &str,
        prop: Option<&str>,
        cli: (Option<&str>, Option<&str>),
        hints: Option<IdentityHints>,
    ) -> (ModuleSetMeta, Vec<String>) {
        let (home, inputs) = scratch(name);
        let dir = inputs.join("vendor_dlkm");
        write(&dir.join("lib/modules/a.ko"), b"A");
        if let Some(prop) = prop {
            write(&dir.join("etc/build.prop"), prop.as_bytes());
        }
        let args = vec![dir.display().to_string()];
        let (outcome, notes) = crate::infra::progress::capture(|| {
            extract(
                &home,
                &ExtractRequest {
                    inputs: &args,
                    name: "id",
                    device: cli.0,
                    firmware: cli.1,
                    flavor: Flavor::Gki,
                    system_dlkm_release: None,
                    force: false,
                    ota: None,
                    identity: hints,
                    absent: &[],
                },
                &mut no_runner,
            )
        });
        (outcome.unwrap().meta, notes)
    }

    fn hints(name: Option<&str>) -> Option<IdentityHints> {
        Some(IdentityHints {
            file_name_firmware: name.map(str::to_string),
            metadata_device: Some("metadev".to_string()),
            metadata_firmware: Some("metafw".to_string()),
        })
    }

    #[test]
    fn device_and_firmware_defaults_follow_a_fixed_order() {
        let (meta, notes) = identity_run(
            "id1",
            Some(PROP),
            (None, None),
            hints(Some("OS4.0.0.44.XPBCNXM")),
        );
        assert_eq!(meta.device.as_deref(), Some("popsicle"));
        assert_eq!(meta.device_source.as_deref(), Some("build.prop"));
        assert_eq!(meta.firmware.as_deref(), Some("OS4.0.0.44.XPBCNXM"));
        assert_eq!(meta.firmware_source.as_deref(), Some("ota-filename"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("OS4.0.0.43.XPBCN") && n.contains("OS4.0.0.44.XPBCNXM"))
        );

        let (meta, notes) = identity_run("id2", Some(PROP), (None, None), hints(None));
        assert_eq!(meta.firmware.as_deref(), Some("OS4.0.0.43.XPBCN"));
        assert_eq!(meta.firmware_source.as_deref(), Some("build.prop"));
        assert!(notes.iter().all(|n| !n.contains("build.prop says")));

        let (meta, _) = identity_run("id3", None, (None, None), hints(None));
        assert_eq!(meta.device.as_deref(), Some("metadev"));
        assert_eq!(meta.device_source.as_deref(), Some("ota-metadata"));
        assert_eq!(meta.firmware.as_deref(), Some("metafw"));
        assert_eq!(meta.firmware_source.as_deref(), Some("ota-metadata"));

        let (meta, _) = identity_run(
            "id4",
            Some(PROP),
            (Some("mydev"), Some("myfw")),
            hints(Some("X")),
        );
        assert_eq!(meta.device.as_deref(), Some("mydev"));
        assert_eq!(meta.firmware.as_deref(), Some("myfw"));
        assert_eq!((meta.device_source, meta.firmware_source), (None, None));

        let (meta, _) = identity_run("id5", Some(PROP), (None, None), None);
        assert_eq!((meta.device.clone(), meta.firmware.clone()), (None, None));
        let text = meta.to_toml().unwrap();
        assert!(!text.contains("_source"));
    }

    #[test]
    fn qemu_skip_entries_are_optional_validated_and_saved() {
        let (home, inputs) = scratch("qskip");
        let (boot, vendor_boot) = images(&inputs);
        let outcome = run(&home, &args(&[&boot, &vendor_boot]), "q").unwrap();
        let mut meta = outcome.meta;
        assert!(meta.qemu_skip.is_empty());
        let plain = meta.to_toml().unwrap();
        assert!(!plain.contains("qemu_skip"));
        assert!(
            ModuleSetMeta::from_toml(&plain)
                .unwrap()
                .qemu_skip
                .is_empty()
        );

        meta.add_qemu_skip("close_loop", "reads AMU counters")
            .unwrap();
        meta.add_qemu_skip("other-mod", "second").unwrap();
        meta.add_qemu_skip("close_loop", "new reason").unwrap();
        assert_eq!(meta.qemu_skip.len(), 2);
        save_meta(&home, &meta).unwrap();
        let text = fs::read_to_string(outcome.dir.join(META_FILE)).unwrap();
        assert!(text.contains(
            "qemu_skip = [\n  {\n    module = \"close_loop\",\n    reason = \"new reason\",\n  },"
        ));
        assert_eq!(load(&home, "q").unwrap(), meta);
        assert_eq!(list(&home).unwrap()[0].qemu_skip.len(), 2);

        assert!(meta.remove_qemu_skip("other_mod"));
        assert!(!meta.remove_qemu_skip("other_mod"));
        assert_eq!(meta.qemu_skip.len(), 1);

        for bad in ["close_loop.ko", "", "a/b", "has space"] {
            assert!(meta.add_qemu_skip(bad, "r").is_err(), "{bad}");
        }
        assert!(meta.add_qemu_skip("fine", "  ").is_err());
        let with = |entries: &str| format!("{plain}\n{entries}");
        let entry = |module: &str, reason: &str| {
            format!("[[qemu_skip]]\nmodule = \"{module}\"\nreason = \"{reason}\"\n")
        };
        let parsed = ModuleSetMeta::from_toml(&with(&entry("a", "r"))).unwrap();
        assert_eq!(parsed.qemu_skip[0].module, "a");
        for (text, wanted) in [
            (entry("a", "r") + &entry("a", "s"), "twice"),
            (entry("a-b", "r") + &entry("a_b", "s"), "twice"),
            (entry("a", " "), "needs a reason"),
            (entry("a.ko", "r"), "without .ko"),
            (format!("{}extra = 1\n", entry("a", "r")), "unknown field"),
        ] {
            let err = format!("{:#}", ModuleSetMeta::from_toml(&with(&text)).unwrap_err());
            assert!(err.contains(wanted), "{wanted}: {err}");
        }
    }

    #[test]
    fn system_dlkm_version_is_chosen_from_the_boot_kernel() {
        let (home, inputs) = scratch("select");
        let (boot, _) = images(&inputs);
        let system = inputs.join("system_dlkm");
        system_dlkm(&system);

        let err = format!("{:#}", run(&home, &args(&[&system]), "a").unwrap_err());
        assert!(err.contains("--system-dlkm-release"), "{err}");

        let mut chosen = request(&[], "unused");
        let list = args(&[&system]);
        chosen.inputs = &list;
        chosen.name = "b";
        chosen.system_dlkm_release = Some(GOOGLE);
        let outcome = extract(&home, &chosen, &mut no_runner).unwrap();
        assert_eq!(
            outcome.meta.partitions["system_dlkm"].release.as_deref(),
            Some(GOOGLE)
        );
        chosen.system_dlkm_release = Some("nope");
        chosen.name = "c";
        assert!(extract(&home, &chosen, &mut no_runner).is_err());

        fs::rename(
            system.join("lib/modules").join(RELEASE),
            system.join("lib/modules/6.1.1-other"),
        )
        .unwrap();
        let err = format!(
            "{:#}",
            run(&home, &args(&[&boot, &system]), "d").unwrap_err()
        );
        assert!(err.contains("matches the boot image kernel"), "{err}");
        assert!(err.contains("--system-dlkm-release"), "{err}");

        fs::remove_dir_all(system.join("lib/modules/6.1.1-other")).unwrap();
        let outcome = run(&home, &args(&[&boot, &system]), "e").unwrap();
        assert_eq!(
            outcome.meta.partitions["system_dlkm"].release.as_deref(),
            Some(GOOGLE)
        );
    }

    #[test]
    fn inputs_that_cannot_be_classified_are_rejected() {
        let (home, inputs) = scratch("classify");
        let (boot, vendor_boot) = images(&inputs);
        let unknown = inputs.join("mystery");
        write(&unknown.join("lib/modules/x.ko"), b"x");
        let err = run(&home, &args(&[&unknown]), "a").unwrap_err().to_string();
        assert!(err.contains("which partition"), "{err}");
        let junk = inputs.join("junk.img");
        write(&junk, &[7u8; 4096]);
        let err = run(&home, &args(&[&junk]), "a").unwrap_err().to_string();
        assert!(err.contains("not a boot image"), "{err}");
        let err = run(&home, &args(&[&boot]), "a").unwrap_err().to_string();
        assert!(err.contains("no module source"), "{err}");
        let err = run(&home, &args(&[&vendor_boot, &vendor_boot]), "a")
            .unwrap_err()
            .to_string();
        assert!(err.contains("given twice"), "{err}");
        let wrong = format!("system_dlkm={}", vendor_boot.display());
        let err = run(&home, &[wrong], "a").unwrap_err().to_string();
        assert!(err.contains("but it is a vendor_boot"), "{err}");
        let err = run(&home, &args(&[&vendor_boot]), "bad/name")
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid module set name"), "{err}");
        let old = inputs.join("old.img");
        let mut image = synth::boot_v4(b"");
        image[40..44].copy_from_slice(&2u32.to_le_bytes());
        write(&old, &image);
        let err = format!(
            "{:#}",
            run(&home, &args(&[&old, &vendor_boot]), "a").unwrap_err()
        );
        assert!(err.contains("version 2 is not supported"), "{err}");
        let empty = inputs.join("vendor_dlkm");
        fs::create_dir_all(empty.join("lib/modules")).unwrap();
        let err = format!("{:#}", run(&home, &args(&[&empty]), "a").unwrap_err());
        assert!(err.contains("no .ko modules"), "{err}");
        assert!(list_names(&home).is_empty());
    }

    #[test]
    fn set_directories_are_accepted_as_a_whole() {
        let (home, inputs) = scratch("setdir");
        write(&inputs.join("vendor_boot/a.ko"), b"A");
        write(&inputs.join("vendor_dlkm/b.ko"), b"B");
        write(&inputs.join("vendor_dlkm/modules.load"), b"b.ko\n");
        let outcome = run(&home, &args(&[&inputs]), "whole").unwrap();
        assert_eq!(outcome.meta.partitions.len(), 2);
        assert_eq!(outcome.meta.kmi, None);
    }

    #[test]
    fn meta_round_trips_through_toml() {
        let (home, inputs) = scratch("meta");
        let (boot, vendor_boot) = images(&inputs);
        let outcome = run(&home, &args(&[&boot, &vendor_boot]), "m").unwrap();
        let text = outcome.meta.to_toml().unwrap();
        assert_eq!(ModuleSetMeta::from_toml(&text).unwrap(), outcome.meta);
        assert!(text.starts_with("name = \"m\"\ndevice = \"aurora\"\n"));
        assert!(text.contains("firmware = \"OS3\"\nflavor = \"gki\"\n"));
        assert!(text.contains("[partitions]\nvendor_boot = {\n"));
        assert!(text.contains("\n  module_sha256 = {\n"));
        assert!(!text.contains("other_releases"));
        assert!(load(&home, "missing").is_err());
    }

    fn base_dtb(model: &str, compatible: &[&str], child: &[&str]) -> Vec<u8> {
        use crate::image::fdt::synth::{Node, dtb, strings};
        dtb(&Node {
            name: "",
            props: vec![
                ("model", strings(&[model])),
                ("compatible", strings(compatible)),
            ],
            children: vec![Node {
                name: "soc",
                props: vec![("compatible", strings(child))],
                children: Vec::new(),
            }],
        })
    }

    fn snapshot_images(dir: &Path) -> Vec<String> {
        use crate::image::fdt::synth::{Node, dtb, dtbo, strings};
        let boot = dir.join("boot.img");
        write(
            &boot,
            &synth::boot_v4_cmdline(&gzip(&synth::kernel_image(RELEASE)), "kasan=off"),
        );
        let ramdisk = cpio::newc(&[
            ("lib/modules/one.ko", synth::FILE, b"ONE"),
            ("lib/modules/modules.load", synth::FILE, b"one.ko\n"),
        ]);
        let mut section = base_dtb(
            "Qualcomm Technologies, Inc. Pineapple SoC",
            &["qcom,pineapple", "qcom,pineapple-mtp"],
            &["simple-bus"],
        );
        section.extend([0u8; 4]);
        section.extend(base_dtb(
            "Qualcomm Technologies, Inc. Pineapple v2 SoC",
            &["qcom,pineapple"],
            &["qcom,cpufreq-epss"],
        ));
        let vendor_boot = dir.join("vendor_boot.img");
        write(
            &vendor_boot,
            &synth::vendor_boot_v4_full(
                &[(1, "", encode_legacy(&ramdisk, 50))],
                "console=ttyMSM0 android_arch_task_struct_size=1024",
                &section,
                "androidboot.hardware = qcom\n\n  androidboot.memcg = 1  \n",
            ),
        );
        let overlay = dtb(&Node {
            name: "",
            props: vec![("model", strings(&["Overlay board"]))],
            children: vec![Node {
                name: "fragment@0",
                props: vec![("compatible", strings(&["xiaomi,aurora", "simple-bus"]))],
                children: Vec::new(),
            }],
        });
        let dtbo_img = dir.join("dtbo.img");
        write(&dtbo_img, &dtbo(&[overlay]));
        let vendor = dir.join("vendor_dlkm");
        write(&vendor.join("lib/modules/v.ko"), b"V");
        write(
            &vendor.join("etc/build.prop"),
            b"ro.vendor_dlkm.build.fingerprint=Xiaomi/aurora/aurora:15/VENDOR:user/release-keys\n",
        );
        let system = dir.join("system_dlkm");
        write(&system.join("lib/modules/s.ko"), b"S");
        write(
            &system.join("etc/build.prop"),
            b"ro.system_dlkm.build.fingerprint=Xiaomi/aurora/aurora:16/SYSTEM:user/release-keys\n",
        );
        args(&[&boot, &vendor_boot, &dtbo_img, &vendor, &system])
    }

    fn dt_tree(source: &str, index: usize, model: Option<&str>, compatible: &[&str]) -> DtTree {
        DtTree {
            source: source.to_string(),
            index,
            model: model.map(String::from),
            compatible: compatible.iter().map(|c| c.to_string()).collect(),
        }
    }

    /// What `snapshot_images` gives, with or without its dtbo
    fn snapshot_dt(with_dtbo: bool) -> DtMeta {
        let mut trees = vec![
            dt_tree(
                "vendor_boot",
                0,
                Some("Qualcomm Technologies, Inc. Pineapple SoC"),
                &["qcom,pineapple", "qcom,pineapple-mtp", "simple-bus"],
            ),
            dt_tree(
                "vendor_boot",
                1,
                Some("Qualcomm Technologies, Inc. Pineapple v2 SoC"),
                &["qcom,cpufreq-epss", "qcom,pineapple"],
            ),
        ];
        let mut sources = vec!["vendor_boot".to_string()];
        if with_dtbo {
            trees.push(dt_tree(
                "dtbo",
                0,
                Some("Overlay board"),
                &["simple-bus", "xiaomi,aurora"],
            ));
            sources.push("dtbo".to_string());
        }
        DtMeta { sources, trees }
    }

    #[test]
    fn fingerprint_command_line_and_device_tree_are_recorded() {
        let (home, inputs) = scratch("snapshot");
        let list = snapshot_images(&inputs);
        let meta = run(&home, &list, "snap").unwrap().meta;
        assert_eq!(
            meta.fingerprint.as_deref(),
            Some("Xiaomi/aurora/aurora:16/SYSTEM:user/release-keys")
        );
        assert_eq!(
            meta.boot,
            Some(BootMeta {
                cmdline: Some(
                    "console=ttyMSM0 android_arch_task_struct_size=1024 kasan=off".into()
                ),
                bootconfig: Some(vec![
                    "androidboot.hardware = qcom".into(),
                    "androidboot.memcg = 1".into(),
                ]),
            })
        );
        assert_eq!(
            meta.fingerprint_source.as_deref(),
            Some("ro.system_dlkm.build.fingerprint")
        );
        assert_eq!(meta.dt, Some(snapshot_dt(true)));
        let roles: Vec<(&str, &str)> = meta
            .sources
            .iter()
            .map(|s| (s.role.as_str(), s.kind.as_str()))
            .collect();
        assert_eq!(
            roles,
            [
                ("boot", "boot-image"),
                ("vendor_boot", "vendor-boot-image"),
                ("vendor_dlkm", "directory"),
                ("system_dlkm", "directory"),
                ("dtbo", "dtbo-image"),
            ]
        );
        assert!(meta.sources[4].sha256.is_some());
        let keys: Vec<&str> = meta.partitions.keys().map(String::as_str).collect();
        assert_eq!(keys, ["system_dlkm", "vendor_boot", "vendor_dlkm"]);

        let text = meta.to_toml().unwrap();
        assert_eq!(ModuleSetMeta::from_toml(&text).unwrap(), meta);
        assert!(
            text.contains(
                "\nfingerprint = \"Xiaomi/aurora/aurora:16/SYSTEM:user/release-keys\"\nfingerprint_source = \"ro.system_dlkm.build.fingerprint\"\nfirmware = \"OS3\"\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n[boot]\nbootconfig = [\n  \"androidboot.hardware = qcom\",\n  \"androidboot.memcg = 1\",\n]\ncmdline = \"console=ttyMSM0 android_arch_task_struct_size=1024 kasan=off\"\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n[dt]\nsources = [\n  \"vendor_boot\",\n  \"dtbo\",\n]\n\ntrees = [\n  {\n    compatible = [\n      \"qcom,pineapple\",\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n    index = 0,\n    model = \"Overlay board\",\n    source = \"dtbo\",\n  },\n]\n"
            ),
            "{text}"
        );
        assert!(text.find("[boot]") < text.find("[dt]"));
        assert!(text.find("[dt]") < text.find("[partitions]"));
        assert!(!text.contains("[[") && !text.contains("[boot."), "{text}");
    }

    fn without(list: &[String], ends: &[&str]) -> Vec<String> {
        list.iter()
            .filter(|arg| !ends.iter().any(|end| arg.ends_with(end)))
            .cloned()
            .collect()
    }

    #[test]
    fn parts_whose_images_were_not_given_are_left_out() {
        let (home, inputs) = scratch("snapshot-fallback");
        let list = snapshot_images(&inputs);
        // no system_dlkm, no dtbo
        let partial = without(&list, &["system_dlkm", "dtbo.img"]);
        let meta = run(&home, &partial, "fallback").unwrap().meta;
        assert_eq!(
            meta.fingerprint.as_deref(),
            Some("Xiaomi/aurora/aurora:15/VENDOR:user/release-keys")
        );
        assert_eq!(
            meta.fingerprint_source.as_deref(),
            Some("ro.vendor_dlkm.build.fingerprint")
        );
        // without dtbo.img the overlays are unknown: dtbo is not among the complete sources
        assert_eq!(meta.dt, Some(snapshot_dt(false)));
        assert!(meta.boot.as_ref().unwrap().cmdline.is_some());

        // a firmware known to have no dtbo: the vendor_boot trees are all there is
        let mut request = request(&partial, "nodtbo");
        request.absent = &[Partition::Dtbo];
        let meta = extract(&home, &request, &mut no_runner).unwrap().meta;
        let dt = meta.dt.unwrap();
        assert_eq!(dt.sources, ["vendor_boot", "dtbo"]);
        assert_eq!(dt.trees, snapshot_dt(false).trees);

        // no boot.img: half a command line is not written; dtbo without vendor_boot: no [dt]
        let no_boot = without(&list, &["boot.img"]);
        let no_boot: Vec<String> = no_boot
            .into_iter()
            .chain(
                list.iter()
                    .filter(|a| a.ends_with("vendor_boot.img"))
                    .cloned(),
            )
            .collect();
        let meta = run(&home, &no_boot, "noboot").unwrap().meta;
        let boot = meta.boot.unwrap();
        assert_eq!(boot.cmdline, None);
        assert_eq!(boot.bootconfig.unwrap().len(), 2);
        // boot.img without vendor_boot: no half command line, so no [boot]
        let only_boot: Vec<String> = without(&list, &["boot.img", "dtbo.img"])
            .into_iter()
            .chain(list.iter().filter(|a| a.ends_with("/boot.img")).cloned())
            .collect();
        assert!(only_boot.iter().any(|a| a.ends_with("/boot.img")));
        assert!(!only_boot.iter().any(|a| a.ends_with("vendor_boot.img")));
        let meta = run(&home, &only_boot, "onlyboot").unwrap().meta;
        assert_eq!((meta.boot, meta.dt), (None, None));
        assert_eq!(meta.kmi.as_deref(), Some("android14-6.1:11"));
        let only_dtbo = without(&list, &["boot.img"]);
        let meta = run(&home, &only_dtbo, "onlydtbo").unwrap().meta;
        assert_eq!((meta.boot, meta.dt), (None, None));

        // vendor_boot without a DTB section or bootconfig
        let (home, inputs) = scratch("snapshot-plain");
        let (_, vendor_boot) = images(&inputs);
        let meta = run(&home, &args(&[&vendor_boot]), "plain").unwrap().meta;
        assert_eq!(meta.fingerprint, None);
        assert_eq!(meta.dt, None);
        assert_eq!(
            meta.boot,
            Some(BootMeta {
                cmdline: None,
                bootconfig: Some(Vec::new()),
            })
        );
        let text = meta.to_toml().unwrap();
        assert!(text.contains("\n[boot]\nbootconfig = []\n\n"), "{text}");
        assert!(!text.contains("cmdline"), "{text}");
    }

    #[test]
    fn unreadable_device_trees_leave_out_dt_with_a_warning() {
        let (home, inputs) = scratch("snapshot-damaged");
        let list = snapshot_images(&inputs);
        let dtbo_path = inputs.join("dtbo.img");
        let mut data = fs::read(&dtbo_path).unwrap();
        let len = data.len();
        data.truncate(len - 8);
        let total = (len - 8) as u32;
        data[4..8].copy_from_slice(&total.to_be_bytes());
        fs::write(&dtbo_path, data).unwrap();
        let (outcome, notes) = crate::infra::progress::capture(|| {
            extract(&home, &request(&list, "bad"), &mut no_runner)
        });
        let outcome = outcome.unwrap();
        assert_eq!(outcome.meta.dt, None);
        assert!(outcome.meta.boot.is_some() && outcome.meta.fingerprint.is_some());
        assert_eq!(outcome.meta.partitions.len(), 3);
        assert_eq!(outcome.warnings.len(), 1);
        let warning = &outcome.warnings[0];
        assert_eq!(warning.code, DT_UNREADABLE);
        assert!(warning.message.contains("dtbo.img"), "{}", warning.message);
        assert!(!warning.hint.is_empty());
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("warning[moduleset.dt_unreadable]: ")),
            "{:?}",
            notes
        );
        assert!(load(&home, "bad").unwrap().dt.is_none());

        // a DTB section that is neither concatenated trees nor a dtbo image
        let ramdisk = cpio::newc(&[
            ("lib/modules/one.ko", synth::FILE, b"ONE"),
            ("lib/modules/modules.load", synth::FILE, b"one.ko\n"),
        ]);
        let vendor_boot = inputs.join("odd/vendor_boot.img");
        write(
            &vendor_boot,
            &synth::vendor_boot_v4_full(
                &[(1, "", encode_legacy(&ramdisk, 50))],
                "",
                b"not a tree",
                "",
            ),
        );
        let outcome = run(&home, &args(&[&vendor_boot]), "odd").unwrap();
        assert_eq!(outcome.meta.dt, None);
        assert_eq!(outcome.warnings[0].code, DT_UNREADABLE);
        assert!(outcome.warnings[0].message.contains("DTB section"));
        assert_eq!(outcome.meta.partitions["vendor_boot"].modules, 1);
    }

    #[test]
    fn meta_without_the_snapshot_fields_still_loads() {
        let text = "name = \"old\"\nextracted_at = \"2026-10-24T00:55:57Z\"\nflavor = \"gki\"\ntool_version = \"0.1.0\"\nsources = []\n\n[partitions]\n";
        let meta = ModuleSetMeta::from_toml(text).unwrap();
        assert_eq!((meta.fingerprint, meta.boot, meta.dt), (None, None, None));
        let partial = ModuleSetMeta::from_toml(&format!("{text}\n[boot]\n\n[dt]\n")).unwrap();
        assert_eq!(partial.boot, Some(BootMeta::default()));
        assert_eq!(partial.dt, Some(DtMeta::default()));
        let old = ModuleSetMeta::from_toml(text).unwrap();
        assert!(!old.to_toml().unwrap().contains("[boot]"));
    }

    #[test]
    fn input_arguments_are_split_into_partition_and_path() {
        assert_eq!(
            Input::parse("vendor_dlkm=/x/y"),
            Input {
                partition: Some(Partition::VendorDlkm),
                path: PathBuf::from("/x/y")
            }
        );
        assert_eq!(Input::parse("other=/x").partition, None);
        assert_eq!(Input::parse("/x/vendor_dlkm.img").partition, None);
        assert_eq!(
            Partition::from_file_stem(Path::new("/f/system_dlkm_a.img")),
            Some(Partition::SystemDlkm)
        );
        assert_eq!(Partition::from_file_stem(Path::new("modem.img")), None);
    }
}
