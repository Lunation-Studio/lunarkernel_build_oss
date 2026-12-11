// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::build::not_loaded::ModulesNotLoaded;
use crate::build::{BUILD_FILE, dist_relative};
use crate::config::{Flavor, Generation, Project, Repo, Source, normalize};
use crate::device::load::{self as load_model, Model, Slot};
use crate::device::modules::{self, ModuleLists};
use crate::device::moduleset::{self, ModuleSetMeta};
use crate::image::bootimg::{self, Kmi};
use crate::infra::error::{ConfigError, ErrorExt};
use crate::infra::home::Home;
use crate::infra::remote::{Fetcher, GitRef};
use crate::infra::report::{EXIT_OK, EXIT_VERIFY};
use crate::kmi::kernelinfo;
use crate::kmi::modcheck::{self, ModuleInfo};
use crate::kmi::{self, Export};
use crate::plugin::keys::Effect;
use crate::source;
use crate::source::content;

pub const REPORT_DIR: &str = "verify";
pub const PARTITIONS: [&str; 3] = ["vendor_boot", "vendor_dlkm", "system_dlkm"];
pub const FIRST_STAGE_PARTITION: &str = "vendor_boot";
pub const SECOND_STAGE_PARTITION: &str = "vendor_dlkm";
pub const GKI_PARTITION: &str = "system_dlkm";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemDlkmLoad {
    Dependencies,
    List,
}

impl SystemDlkmLoad {
    pub fn label(self) -> &'static str {
        match self {
            SystemDlkmLoad::Dependencies => "dependencies",
            SystemDlkmLoad::List => "list",
        }
    }
}
pub const BUILTIN_FILE: &str = "modules.builtin";
const KERNEL: &str = "kernel";
const KERNEL_MODULE_COLUMN: &str = "vmlinux";
const STG_CACHE: &str = "cache/stg";
const STG_NAME: &str = "abi_gki_aarch64.stg";
const STG_SHA_NAME: &str = "abi_gki_aarch64.stg.sha256";
const VERMAGIC_SCAN_LIMIT: usize = 256;
const TOP_SYMBOLS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtectedExports {
    Deleted,
    Kept,
    Absent,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefKmi {
    pub branch: String,
    pub generation: Option<u32>,
}

impl RefKmi {
    pub fn label(&self) -> String {
        match self.generation {
            Some(generation) => format!("{}:{generation}", self.branch),
            None => format!("{}:?", self.branch),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let (branch, generation) = text
            .rsplit_once(':')
            .with_context(|| format!("KMI {text:?} must look like android14-6.1:11"))?;
        let generation: u32 = generation
            .parse()
            .with_context(|| format!("KMI generation {generation:?} is not a number"))?;
        if branch.is_empty() {
            bail!("KMI {text:?} has no branch");
        }
        Ok(Self {
            branch: branch.to_string(),
            generation: Some(generation),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Reference {
    pub kind: &'static str,
    pub label: String,
    pub exports: BTreeMap<String, Export>,
    pub complete: bool,
    pub kmi_symbols: Option<BTreeSet<String>>,
    pub flavor: Option<Flavor>,
    pub kmi: Option<RefKmi>,
    pub kernel_release: Option<String>,
    pub vermagic: Option<String>,
    pub builtin: Option<BTreeSet<String>>,
    pub kernel_blocklist: BTreeSet<String>,
    pub kernel_blocklist_sources: BTreeMap<String, Vec<String>>,
    /// What the build's unsafe keys do to module loading (build.json
    /// `unsafe_effects`); empty for other references.
    pub unsafe_effects: Vec<Effect>,
    pub protected_exports: ProtectedExports,
    pub ignored_module_exports: usize,
    pub notes: Vec<String>,
    pub dist: Option<PathBuf>,
    pub stg_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReferenceInfo {
    pub kind: &'static str,
    pub label: String,
    pub kernel_exports: usize,
    pub complete: bool,
    pub flavor: Option<Flavor>,
    pub kmi: Option<String>,
    pub kernel_release: Option<String>,
    pub vermagic: Option<String>,
    pub builtin_modules: Option<usize>,
    pub kmi_symbols: Option<usize>,
    pub kernel_blocklist: Vec<String>,
    pub kernel_blocklist_sources: BTreeMap<String, Vec<String>>,
    pub unsafe_effects: Vec<Effect>,
    pub protected_exports: ProtectedExports,
    pub ignored_module_exports: usize,
    pub stg_sha256: Option<String>,
}

impl Reference {
    /// Whether module loads skip the CRC and vermagic checks.
    pub fn ignores_versions(&self) -> bool {
        self.unsafe_effects.contains(&Effect::ModuleVersionsIgnored)
    }

    pub fn info(&self) -> ReferenceInfo {
        ReferenceInfo {
            kind: self.kind,
            label: self.label.clone(),
            kernel_exports: self.exports.len(),
            complete: self.complete,
            flavor: self.flavor,
            kmi: self.kmi.as_ref().map(RefKmi::label),
            kernel_release: self.kernel_release.clone(),
            vermagic: self.vermagic.clone(),
            builtin_modules: self.builtin.as_ref().map(BTreeSet::len),
            kmi_symbols: self.kmi_symbols.as_ref().map(BTreeSet::len),
            kernel_blocklist: self.kernel_blocklist.iter().cloned().collect(),
            kernel_blocklist_sources: self.kernel_blocklist_sources.clone(),
            unsafe_effects: self.unsafe_effects.clone(),
            protected_exports: self.protected_exports,
            ignored_module_exports: self.ignored_module_exports,
            stg_sha256: self.stg_sha256.clone(),
        }
    }
}

impl Reference {
    pub fn add_kernel_blocklist<S: AsRef<str>>(&mut self, names: &[S], origin: &str) {
        for name in names {
            let name = modules::module_name(name.as_ref());
            if name.is_empty() {
                continue;
            }
            let origins = self
                .kernel_blocklist_sources
                .entry(name.clone())
                .or_default();
            if !origins.iter().any(|o| o == origin) {
                origins.push(origin.to_string());
                origins.sort();
            }
            self.kernel_blocklist.insert(name);
        }
    }
}

pub fn kernel_exports(symvers: &str) -> (BTreeMap<String, Export>, usize) {
    let all = kmi::parse_symvers(symvers);
    let total = all.len();
    let kernel: BTreeMap<String, Export> = all
        .into_iter()
        .filter(|(_, export)| export.module == KERNEL_MODULE_COLUMN)
        .collect();
    let ignored = total - kernel.len();
    (kernel, ignored)
}

pub fn kernel_vermagic(image: &[u8], release: &str) -> Option<String> {
    let needle = format!("{release} ");
    let mut from = 0;
    while let Some(found) = bootimg::find(&image[from..], needle.as_bytes()) {
        let at = from + found;
        let start = at + needle.len();
        let rest = &image[start..];
        let window = &rest[..rest.len().min(VERMAGIC_SCAN_LIMIT)];
        if (at == 0 || image[at - 1] == 0)
            && !window.is_empty()
            && let Some(end) = window.iter().position(|b| *b == 0)
        {
            let text = &window[..end];
            if !text.is_empty()
                && text
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b' '))
            {
                return Some(format!("{release} {}", String::from_utf8_lossy(text)));
            }
        }
        from = start;
    }
    None
}

pub fn builtin_names(text: &str) -> BTreeSet<String> {
    modules::parse_load(text)
        .iter()
        .map(|file| modules::module_name(file))
        .collect()
}

/// The finished build `id` and its directory, by ID only: an error when it
/// is no longer there, never another build.
pub fn resolve_build_id(home: &Home, id: &str) -> Result<(String, PathBuf)> {
    let direct = home.join(dist_relative(id))?;
    if direct.join(BUILD_FILE).is_file() {
        return Ok((id.to_string(), direct));
    }
    Err(ConfigError::new(format!(
        "build {id} is no longer in {}",
        home.join("dist")?.display()
    ))
    .with_code("build.not_found")
    .with_hint("run the command again")
    .into())
}

pub fn resolve_build(home: &Home, selector: &str) -> Result<(String, PathBuf)> {
    let direct = home.join(dist_relative(selector))?;
    if direct.join(BUILD_FILE).is_file() {
        return Ok((selector.to_string(), direct));
    }
    let dist = home.join("dist")?;
    let mut newest: Option<(String, String)> = None;
    if dist.is_dir() {
        for entry in
            fs::read_dir(&dist).with_context(|| format!("cannot read {}", dist.display()))?
        {
            let entry = entry?;
            let Ok(text) = fs::read_to_string(entry.path().join(BUILD_FILE)) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if record["profile"].as_str() != Some(selector) {
                continue;
            }
            let built = record["built_at"].as_str().unwrap_or("").to_string();
            let id = entry.file_name().to_string_lossy().into_owned();
            if newest.as_ref().is_none_or(|(b, i)| (&built, &id) > (b, i)) {
                newest = Some((built, id));
            }
        }
    }
    match newest {
        Some((_, id)) => {
            let dir = home.join(dist_relative(&id))?;
            Ok((id, dir))
        }
        None => Err(ConfigError::new(format!(
            "{selector:?} is neither a finished build in {} nor a profile with a finished build",
            dist.display()
        ))
        .with_code("build.not_found")
        .with_hint("build a configured profile or pass the id of a finished build")
        .with_next("lunar build --help")
        .into()),
    }
}

pub fn load_build(project: &Project, home: &Home, selector: &str) -> Result<Reference> {
    let (id, dist) = resolve_build(home, selector)?;
    let text = fs::read_to_string(dist.join(BUILD_FILE))
        .with_context(|| format!("cannot read {}", dist.join(BUILD_FILE).display()))?;
    let record: serde_json::Value =
        serde_json::from_str(&text).context("cannot parse build.json")?;
    // A stopped build compiled nothing; whatever lies in its directory is
    // not what it built, and its inspect record was exempted for that.
    if !record["until"].is_null() {
        return Err(ConfigError::new(format!(
            "{} records a build that stopped before anything was compiled (until {}); it is not a finished build",
            dist.join(BUILD_FILE).display(),
            record["until"]
        ))
        .with_code("build.not_found")
        .with_hint("verify a build that ran to the end")
        .with_next("lunar build --help")
        .into());
    }
    let source = project.source(
        record["source"]
            .as_str()
            .context("build.json has no source")?,
    )?;
    let release = record["kernel_release"]
        .as_str()
        .context("build.json has no kernel_release")?
        .to_string();
    let Some(symvers_path) = kmi::find_symvers(&dist) else {
        bail!(
            "{} has no symvers file (is it a finished build?)",
            dist.display()
        );
    };
    let symvers = fs::read_to_string(&symvers_path)
        .with_context(|| format!("cannot read {}", symvers_path.display()))?;
    let (exports, ignored) = kernel_exports(&symvers);
    let unsafe_effects = recorded_effects(&record)?;
    crate::plugin::scan_record::check(project, home, &record)?;
    let force = unsafe_effects.contains(&Effect::ModuleVersionsIgnored);
    let mut notes = Vec::new();
    let vermagic = match fs::read(dist.join("Image")) {
        Ok(image) => {
            let found = kernel_vermagic(&image, &release);
            if found.is_none() {
                notes.push(if force {
                    "vermagic is never compared by this kernel (an unsafe key of the build has the effect module_versions_ignored); the Image does not even contain the version magic".to_string()
                } else {
                    format!(
                        "vermagic check skipped: the version magic of {release} was not found in the Image"
                    )
                });
            }
            found
        }
        Err(_) => {
            notes.push("vermagic check skipped: the build has no Image".to_string());
            None
        }
    };
    let builtin = match kmi::read_optional(&dist.join(BUILTIN_FILE))? {
        Some(text) => Some(builtin_names(&text)),
        None => {
            notes.push(format!(
                "built-in module name check skipped: the build has no {BUILTIN_FILE}; build again with this lunar version"
            ));
            None
        }
    };
    let kmi_symbols = match kmi::read_optional(&dist.join(kmi::TREE_DIR).join(&source.kmi.stg))? {
        Some(text) => Some(kmi::parse_stg(&text).into_keys().collect()),
        None => {
            notes.push(
                "no KMI symbol table in the build; kernel symbols outside the KMI are not listed"
                    .to_string(),
            );
            None
        }
    };
    let deleted = record["deleted_files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|f| f.as_str())
                .any(|f| source.layout.protected_exports.iter().any(|p| p == f))
        })
        .unwrap_or(false);
    let mut reference = Reference {
        kind: "build",
        label: id,
        exports,
        complete: true,
        kmi_symbols,
        flavor: Some(source.flavor),
        kmi: Kmi::from_release(&release).map(|k| RefKmi {
            branch: k.branch,
            generation: Some(k.generation),
        }),
        kernel_release: Some(release),
        vermagic,
        builtin,
        kernel_blocklist: BTreeSet::new(),
        kernel_blocklist_sources: BTreeMap::new(),
        unsafe_effects,
        protected_exports: if source.layout.protected_exports.is_empty() {
            ProtectedExports::Absent
        } else if deleted {
            ProtectedExports::Deleted
        } else {
            ProtectedExports::Kept
        },
        ignored_module_exports: ignored,
        notes,
        dist: Some(dist),
        stg_sha256: None,
    };
    let built = match &record["expect"]["modules_not_loaded"] {
        serde_json::Value::Null => ModulesNotLoaded::default(),
        value => serde_json::from_value::<ModulesNotLoaded>(value.clone())
            .context("cannot parse expect.modules_not_loaded of build.json")?,
    };
    for name in &built.names {
        let origins = built.sources.get(name).filter(|o| !o.is_empty());
        for origin in origins.map_or(&[][..], Vec::as_slice) {
            reference.add_kernel_blocklist(&[name], origin);
        }
        if origins.is_none() {
            reference.add_kernel_blocklist(&[name], "build");
        }
    }
    Ok(reference)
}

pub fn load_stock(path: &Path) -> Result<Reference> {
    let loaded = kernelinfo::load_kernel(path)?;
    let info = kernelinfo::inspect(&loaded.image);
    if info.exports.is_empty() {
        bail!(
            "no exported symbols could be read from {}: {}",
            path.display(),
            if info.warnings.is_empty() {
                "the kernel exports nothing".to_string()
            } else {
                info.warnings.join("; ")
            }
        );
    }
    let release = info.release.clone();
    let vermagic = release
        .as_deref()
        .and_then(|release| kernel_vermagic(&loaded.image, release));
    let mut notes = vec![
        "the exports and CRCs come from the kernel image itself (ksymtab and kcrctab); the built-in module name check is skipped".to_string(),
    ];
    if vermagic.is_none() {
        notes.push(
            "vermagic check skipped: the version magic was not found in the image".to_string(),
        );
    }
    let exports = info
        .exports
        .into_iter()
        .map(|export| {
            let kind = if export.gpl {
                "EXPORT_SYMBOL_GPL"
            } else {
                "EXPORT_SYMBOL"
            };
            (
                export.name,
                Export {
                    crc: export.crc,
                    module: KERNEL_MODULE_COLUMN.to_string(),
                    kind: kind.to_string(),
                    namespace: export.namespace,
                },
            )
        })
        .collect();
    Ok(Reference {
        kind: "stock",
        label: path.display().to_string(),
        exports,
        complete: true,
        kmi_symbols: None,
        flavor: None,
        kmi: info.kmi.map(|k| RefKmi {
            branch: k.branch,
            generation: Some(k.generation),
        }),
        kernel_release: release,
        vermagic,
        builtin: None,
        kernel_blocklist: BTreeSet::new(),
        kernel_blocklist_sources: BTreeMap::new(),
        unsafe_effects: Vec::new(),
        protected_exports: ProtectedExports::Unknown,
        ignored_module_exports: 0,
        notes,
        dist: None,
        stg_sha256: None,
    })
}

#[derive(Debug)]
pub struct StgFile {
    pub text: String,
    pub sha256: String,
    pub path: PathBuf,
    pub cached: bool,
}

pub fn fetch_stg(
    home: &Home,
    fetcher: &dyn Fetcher,
    source: &Source,
    tag: &str,
) -> Result<StgFile> {
    source::validate_tag(source, tag)?;
    let Repo::Git { url, .. } = &source.repo else {
        return Err(ConfigError::new(format!(
            "--stg only supports sources with a git repository; {} is a {} source",
            source.id,
            source.repo.kind().as_str()
        ))
        .into());
    };
    let relative = PathBuf::from(STG_CACHE).join(&source.id).join(tag);
    let path = home.join(relative.join(STG_NAME))?;
    let sha_path = home.join(relative.join(STG_SHA_NAME))?;
    if let (Ok(text), Ok(recorded)) = (fs::read_to_string(&path), fs::read_to_string(&sha_path)) {
        let sha256 = content::hex(&Sha256::digest(text.as_bytes()));
        if sha256 == recorded.trim() {
            return Ok(StgFile {
                text,
                sha256,
                path,
                cached: true,
            });
        }
    }
    let file = normalize(&format!("{}/{}", source.layout.kernel_dir, source.kmi.stg));
    let text = fetcher
        .fetch(url, &GitRef::Tag(tag.to_string()), &file)
        .map_err(|err| {
            let details = err
                .details()
                .next(format!("lunar sources tags {}", source.id))
                .next("lunar verify static --help");
            anyhow::anyhow!("cannot download {file} at tag {tag}: {err}").coded(details)
        })?;
    let sha256 = content::hex(&Sha256::digest(text.as_bytes()));
    home.write(relative.join(STG_NAME), &text)?;
    home.write(relative.join(STG_SHA_NAME), format!("{sha256}\n"))?;
    Ok(StgFile {
        text,
        sha256,
        path,
        cached: false,
    })
}

pub fn parse_stg_spec(spec: &str) -> Result<(&str, &str)> {
    match spec.split_once('@') {
        Some((id, tag)) if !id.is_empty() && !tag.is_empty() => Ok((id, tag)),
        _ => Err(ConfigError::new(format!(
            "--stg {spec:?} must look like <source id>@<tag>, e.g. android14-6.1@android14-6.1-2025-06_r17"
        ))
        .with_code("cli.argument_invalid")
        .with_hint("pass --stg as a source id followed by @ and a release tag")
        .with_next("lunar sources list")
        .with_next("lunar verify static --help")
        .into()),
    }
}

pub fn load_stg(
    project: &Project,
    home: &Home,
    fetcher: &dyn Fetcher,
    spec: &str,
) -> Result<Reference> {
    let (id, tag) = parse_stg_spec(spec)?;
    let source = project.source(id)?;
    let stg = fetch_stg(home, fetcher, source, tag)?;
    let exports: BTreeMap<String, Export> = kmi::parse_stg(&stg.text)
        .into_iter()
        .map(|(name, crc)| {
            (
                name,
                Export {
                    crc,
                    module: KERNEL_MODULE_COLUMN.to_string(),
                    kind: String::new(),
                    namespace: String::new(),
                },
            )
        })
        .collect();
    let generation = match source.kmi.generation {
        Generation::Value(n) => Some(n),
        Generation::Tree => None,
    };
    let mut notes = vec![
        "the official STG only lists KMI symbols: symbols outside the KMI cannot be judged, and vermagic and built-in module name checks are skipped, and duplicate exports are only checked between modules (the STG also lists symbols that GKI modules export)".to_string(),
    ];
    if stg.cached {
        notes.push(format!("STG taken from the cache {}", stg.path.display()));
    }
    Ok(Reference {
        kind: "stg",
        label: format!("{id}@{tag}"),
        exports,
        complete: false,
        kmi_symbols: None,
        flavor: Some(source.flavor),
        kmi: Some(RefKmi {
            branch: source.kmi.branch.clone(),
            generation,
        }),
        kernel_release: None,
        vermagic: None,
        builtin: None,
        kernel_blocklist: BTreeSet::new(),
        kernel_blocklist_sources: BTreeMap::new(),
        unsafe_effects: Vec::new(),
        protected_exports: ProtectedExports::Unknown,
        ignored_module_exports: 0,
        notes,
        dist: None,
        stg_sha256: Some(stg.sha256),
    })
}

pub fn load_symvers(path: &Path, kmi: Option<&str>, flavor: Option<Flavor>) -> Result<Reference> {
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let (exports, ignored) = kernel_exports(&text);
    let mut notes = vec![
        "vermagic and built-in module name checks are skipped when comparing with a bare symvers file".to_string(),
    ];
    if ignored > 0 {
        notes.push(format!(
            "{ignored} symvers entries are exported by modules of that kernel build, not by vmlinux; they are not treated as kernel exports"
        ));
    }
    let kmi = match kmi {
        Some(text) => Some(RefKmi::parse(text).map_err(|e| ConfigError::new(format!("{e:#}")))?),
        None => {
            notes.push("no --kmi given: the KMI match check is skipped".to_string());
            None
        }
    };
    if flavor.is_none() {
        notes.push("no --flavor given: the flavor match check is skipped".to_string());
    }
    Ok(Reference {
        kind: "symvers",
        label: path.display().to_string(),
        exports,
        complete: true,
        kmi_symbols: None,
        flavor,
        kmi,
        kernel_release: None,
        vermagic: None,
        builtin: None,
        kernel_blocklist: BTreeSet::new(),
        kernel_blocklist_sources: BTreeMap::new(),
        unsafe_effects: Vec::new(),
        protected_exports: ProtectedExports::Unknown,
        ignored_module_exports: ignored,
        notes,
        dist: None,
        stg_sha256: None,
    })
}

#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub partition: String,
    pub file: String,
    pub name: String,
    pub info: ModuleInfo,
}

#[derive(Debug, Clone)]
pub struct LoadedPartition {
    pub name: String,
    pub modules: Vec<LoadedModule>,
    pub lists: ModuleLists,
}

#[derive(Debug, Clone)]
pub struct LoadedSet {
    pub meta: ModuleSetMeta,
    pub partitions: Vec<LoadedPartition>,
}

pub fn read_set(home: &Home, name: &str) -> Result<LoadedSet> {
    let meta = moduleset::load(home, name)?;
    let dir = moduleset::module_set_dir(home, name)?;
    let mut partitions = Vec::new();
    for partition in PARTITIONS {
        if !meta.partitions.contains_key(partition) {
            continue;
        }
        let root = dir.join(partition);
        let mut modules = Vec::new();
        let mut files: Vec<String> = fs::read_dir(&root)
            .with_context(|| format!("cannot read {}", root.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.ends_with(modules::MODULE_SUFFIX))
            .collect();
        files.sort();
        for file in files {
            let path = root.join(&file);
            let data =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let info = modcheck::parse_module(&data)
                .with_context(|| format!("cannot parse {}", path.display()))?;
            let name = info
                .modinfo_value("name")
                .map_or_else(|| modules::module_name(&file), modules::module_name);
            modules.push(LoadedModule {
                partition: partition.to_string(),
                file,
                name,
                info,
            });
        }
        partitions.push(LoadedPartition {
            name: partition.to_string(),
            modules,
            lists: ModuleLists::read(&root)?,
        });
    }
    Ok(LoadedSet { meta, partitions })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Listed,
    Dependency,
    Unlisted,
    NotLoaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModuleStatus {
    Pass,
    Fail,
    ForcedPass,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrcChange {
    pub symbol: String,
    pub expected: String,
    pub actual: String,
    pub provider: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderSymbol {
    pub symbol: String,
    pub module: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateExport {
    pub symbol: String,
    pub owner: String,
    pub order_dependent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportConflict {
    pub symbol: String,
    pub modules: Vec<String>,
    pub order_dependent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Issue {
    MissingSymbols {
        symbols: Vec<String>,
    },
    ProviderNotLoaded {
        symbols: Vec<ProviderSymbol>,
    },
    ProviderBlocked {
        symbols: Vec<ProviderSymbol>,
    },
    CrcMismatch {
        symbols: Vec<CrcChange>,
        forced: bool,
    },
    MissingDeps {
        deps: Vec<String>,
    },
    DependencyFailed {
        deps: Vec<String>,
    },
    DuplicateExports {
        symbols: Vec<DuplicateExport>,
    },
    VermagicMismatch {
        module: String,
        kernel: String,
        forced: bool,
    },
    BuiltinName {
        name: String,
    },
}

impl Issue {
    pub fn label(&self) -> &'static str {
        match self {
            Issue::MissingSymbols { .. } => "missing-symbols",
            Issue::ProviderNotLoaded { .. } => "provider-not-loaded",
            Issue::ProviderBlocked { .. } => "provider-blocked",
            Issue::CrcMismatch { .. } => "crc-mismatch",
            Issue::MissingDeps { .. } => "missing-deps",
            Issue::DependencyFailed { .. } => "dependency-failed",
            Issue::DuplicateExports { .. } => "duplicate-exports",
            Issue::VermagicMismatch { .. } => "vermagic-mismatch",
            Issue::BuiltinName { .. } => "builtin-name",
        }
    }

    pub fn forced(&self) -> bool {
        matches!(
            self,
            Issue::CrcMismatch { forced: true, .. } | Issue::VermagicMismatch { forced: true, .. }
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleResult {
    pub partition: String,
    pub file: String,
    pub name: String,
    pub role: Role,
    pub load_order: Option<usize>,
    pub blocklisted: bool,
    pub blocked: bool,
    pub signed: bool,
    pub vermagic: Option<String>,
    pub shadowed_by: Option<String>,
    pub status: ModuleStatus,
    pub issues: Vec<Issue>,
    pub undetermined: Vec<String>,
    pub outside_kmi: Vec<String>,
}

impl ModuleResult {
    pub fn key(&self) -> String {
        format!("{}/{}", self.partition, self.file)
    }

    pub fn counts_as_failure(&self) -> bool {
        self.status == ModuleStatus::Fail
            && self.shadowed_by.is_none()
            && self.role != Role::NotLoaded
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionSummary {
    pub partition: String,
    pub modules: usize,
    pub listed: usize,
    pub passed: usize,
    pub failed: usize,
    pub forced_pass: usize,
    pub blocked: usize,
    pub shadowed: usize,
    pub not_loaded: usize,
    pub reasons: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolCount {
    pub symbol: String,
    pub modules: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutsideSymbol {
    pub symbol: String,
    pub modules: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignatureSummary {
    pub signed: usize,
    pub unsigned: usize,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchCheck {
    pub name: String,
    pub module_set: Option<String>,
    pub reference: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AffectedModules {
    pub missing_symbols: usize,
    pub crc_mismatch: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolView {
    pub assumption: &'static str,
    pub modules_with_missing_symbols: usize,
    pub modules_with_crc_mismatch: usize,
    pub by_partition: BTreeMap<String, AffectedModules>,
    pub missing_symbols: Vec<SymbolCount>,
    pub crc_mismatch_symbols: Vec<SymbolCount>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StaticReport {
    pub module_set: String,
    pub reference: ReferenceInfo,
    pub matches: Vec<MatchCheck>,
    pub partitions: Vec<PartitionSummary>,
    pub modules: Vec<ModuleResult>,
    pub top_missing_symbols: Vec<SymbolCount>,
    pub top_crc_mismatch_symbols: Vec<SymbolCount>,
    pub outside_kmi: Vec<OutsideSymbol>,
    pub outside_kmi_judgeable: bool,
    pub symbol_view: SymbolView,
    pub export_conflicts: Vec<ExportConflict>,
    pub system_dlkm_load: SystemDlkmLoad,
    pub signatures: SignatureSummary,
    pub load_list_missing: BTreeMap<String, Vec<String>>,
    pub notes: Vec<String>,
    pub passed: bool,
    pub exit_code: u8,
}

impl StaticReport {
    pub fn failures(&self) -> impl Iterator<Item = &ModuleResult> {
        self.modules.iter().filter(|m| m.counts_as_failure())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub ignore_kmi: bool,
}

type ModuleExports = BTreeMap<String, (Option<String>, String)>;

struct Sim<'a> {
    set: &'a LoadedSet,
    reference: &'a Reference,
    /// The load lists and their rules, shared with the build preflight.
    model: Model<'a>,
    /// The index in `flat` of the first module of each partition.
    offsets: Vec<usize>,
    flat: Vec<&'a LoadedModule>,
    part_of: Vec<usize>,
    by_name: BTreeMap<&'a str, Vec<usize>>,
    softdeps: BTreeMap<String, (Vec<String>, Vec<String>)>,
    blocklist: BTreeSet<String>,
    listed: BTreeSet<usize>,
    results: Vec<Option<ModuleResult>>,
    loaded: BTreeMap<String, usize>,
    provided: ModuleExports,
    all_exports: ModuleExports,
    blocked_exports: ModuleExports,
    blocked: BTreeSet<String>,
    in_progress: BTreeSet<usize>,
    dep_context: Option<usize>,
    system_load: SystemDlkmLoad,
    parallel: bool,
    parallel_loaded: BTreeSet<usize>,
    deferred: VecDeque<usize>,
    first_module_failed: bool,
    filtered: BTreeSet<usize>,
    order: usize,
}

struct StagePlan {
    first: Vec<usize>,
    second: Vec<(usize, Option<usize>)>,
    filtered: BTreeSet<usize>,
}

fn check_match(
    name: &str,
    set: Option<String>,
    reference: Option<String>,
    ok: Option<bool>,
    ignore: bool,
    problems: &mut Vec<String>,
) -> MatchCheck {
    let status = match ok {
        None => "skipped".to_string(),
        Some(true) => "ok".to_string(),
        Some(false) if ignore => "mismatch (ignored)".to_string(),
        Some(false) => {
            problems.push(format!(
                "{name} differs: module set {} but reference {}",
                set.as_deref().unwrap_or("?"),
                reference.as_deref().unwrap_or("?")
            ));
            "mismatch".to_string()
        }
    };
    MatchCheck {
        name: name.to_string(),
        module_set: set,
        reference,
        status,
    }
}

pub fn check_matches(
    set: &ModuleSetMeta,
    reference: &Reference,
    options: Options,
) -> Result<Vec<MatchCheck>> {
    let mut problems = Vec::new();
    let flavor = check_match(
        "flavor",
        Some(set.flavor.clone()),
        reference.flavor.map(|f| f.as_str().to_string()),
        reference.flavor.map(|f| f.as_str() == set.flavor),
        options.ignore_kmi,
        &mut problems,
    );
    let set_kmi = set.kmi.as_deref().map(RefKmi::parse).transpose()?;
    let branch = check_match(
        "kmi branch",
        set_kmi.as_ref().map(|k| k.branch.clone()),
        reference.kmi.as_ref().map(|k| k.branch.clone()),
        set_kmi
            .as_ref()
            .zip(reference.kmi.as_ref())
            .map(|(a, b)| a.branch == b.branch),
        options.ignore_kmi,
        &mut problems,
    );
    let generation = check_match(
        "kmi generation",
        set_kmi
            .as_ref()
            .and_then(|k| k.generation)
            .map(|g| g.to_string()),
        reference
            .kmi
            .as_ref()
            .and_then(|k| k.generation)
            .map(|g| g.to_string()),
        set_kmi
            .as_ref()
            .and_then(|k| k.generation)
            .zip(reference.kmi.as_ref().and_then(|k| k.generation))
            .map(|(a, b)| a == b),
        options.ignore_kmi,
        &mut problems,
    );
    if !problems.is_empty() {
        return Err(ConfigError::new(format!(
            "the module set does not match the kernel it is checked against ({}); pass --ignore-kmi to check anyway",
            problems.join("; ")
        ))
        .into());
    }
    Ok(vec![flavor, branch, generation])
}

impl<'a> Sim<'a> {
    fn new(set: &'a LoadedSet, reference: &'a Reference) -> Self {
        let mut flat = Vec::new();
        let mut part_of = Vec::new();
        let mut offsets = Vec::new();
        for (index, partition) in set.partitions.iter().enumerate() {
            offsets.push(flat.len());
            for module in &partition.modules {
                flat.push(module);
                part_of.push(index);
            }
        }
        let model = Model::new(
            set.partitions
                .iter()
                .map(|partition| load_model::Partition {
                    name: &partition.name,
                    files: partition.modules.iter().map(|m| m.file.as_str()).collect(),
                    lists: &partition.lists,
                })
                .collect(),
        );
        let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (idx, module) in flat.iter().enumerate() {
            by_name.entry(module.name.as_str()).or_default().push(idx);
        }
        let softdeps = model.softdeps().clone();
        let mut blocklist = BTreeSet::new();
        for partition in &set.partitions {
            blocklist.extend(partition.lists.blocklist.iter().cloned());
        }
        let count = flat.len();
        let mut all_exports: ModuleExports = BTreeMap::new();
        let mut blocked_exports: ModuleExports = BTreeMap::new();
        for module in &flat {
            let target = if reference.kernel_blocklist.contains(&module.name) {
                &mut blocked_exports
            } else {
                &mut all_exports
            };
            for (symbol, crc) in &module.info.exported {
                target
                    .entry(symbol.clone())
                    .or_insert((crc.clone(), module.name.clone()));
            }
        }
        let mut sim = Self {
            set,
            reference,
            model,
            offsets,
            flat,
            part_of,
            by_name,
            softdeps,
            blocklist,
            listed: BTreeSet::new(),
            results: vec![None; count],
            loaded: BTreeMap::new(),
            provided: BTreeMap::new(),
            all_exports,
            blocked_exports,
            blocked: reference.kernel_blocklist.clone(),
            in_progress: BTreeSet::new(),
            dep_context: None,
            system_load: SystemDlkmLoad::List,
            parallel: false,
            parallel_loaded: BTreeSet::new(),
            deferred: VecDeque::new(),
            first_module_failed: false,
            filtered: BTreeSet::new(),
            order: 0,
        };
        sim.system_load = sim.model.system_load();
        let plan = sim.stage_plan();
        sim.listed = plan
            .second
            .iter()
            .map(|(idx, _)| idx)
            .chain(&plan.first)
            .copied()
            .collect();
        sim
    }

    fn partition_index(&self, name: &str) -> Option<usize> {
        self.model.partition_index(name)
    }

    fn idx(&self, slot: Slot) -> usize {
        self.offsets[slot.0] + slot.1
    }

    fn slot(&self, idx: usize) -> Slot {
        let part = self.part_of[idx];
        (part, idx - self.offsets[part])
    }

    fn stage_plan(&self) -> StagePlan {
        let plan = self.model.stage_plan(self.system_load);
        StagePlan {
            first: plan.first.into_iter().map(|slot| self.idx(slot)).collect(),
            second: plan
                .second
                .into_iter()
                .map(|(slot, context)| (self.idx(slot), context))
                .collect(),
            filtered: plan
                .filtered
                .into_iter()
                .map(|slot| self.idx(slot))
                .collect(),
        }
    }

    fn resolve_file(&self, file: &str, prefer: usize) -> Option<usize> {
        self.model
            .resolve_file(file, prefer)
            .map(|slot| self.idx(slot))
    }

    fn missing_load_entries(&self) -> BTreeMap<String, Vec<String>> {
        let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (index, partition) in self.set.partitions.iter().enumerate() {
            for entry in &partition.lists.load {
                if self.resolve_file(entry, index).is_none() {
                    missing
                        .entry(partition.name.clone())
                        .or_default()
                        .push(entry.clone());
                }
            }
        }
        missing
    }

    fn deps_of(&self, idx: usize, context: Option<usize>) -> Vec<String> {
        let module = self.flat[idx];
        if let Some(deps) = self.model.dependencies(self.slot(idx), context) {
            return deps.to_vec();
        }
        module
            .info
            .depends()
            .iter()
            .map(|name| {
                let key = modules::module_name(name);
                self.by_name
                    .get(key.as_str())
                    .and_then(|found| found.first())
                    .map_or_else(
                        || format!("{name}{}", modules::MODULE_SUFFIX),
                        |found| self.flat[*found].file.clone(),
                    )
            })
            .collect()
    }

    fn evaluate(
        &self,
        idx: usize,
        role: Role,
        mod_exports: &ModuleExports,
        missing_deps: Vec<String>,
        failed_deps: Vec<String>,
    ) -> ModuleResult {
        let module = self.flat[idx];
        let info = &module.info;
        let reference = self.reference;
        let force = reference.ignores_versions();
        let mut issues = Vec::new();

        let mut needed: BTreeSet<&str> = info.undefined.iter().map(String::as_str).collect();
        needed.extend(info.versions.iter().map(|(name, _)| name.as_str()));
        let wanted: BTreeMap<&str, &str> = info
            .versions
            .iter()
            .map(|(name, crc)| (name.as_str(), crc.as_str()))
            .collect();
        let mut missing = Vec::new();
        let mut not_loaded = Vec::new();
        let mut provider_blocked = Vec::new();
        let mut undetermined = Vec::new();
        let mut outside = Vec::new();
        let mut crc = Vec::new();
        for symbol in needed {
            let provider_crc: Option<(String, String)> =
                if let Some(export) = reference.exports.get(symbol) {
                    if let Some(kmi) = &reference.kmi_symbols
                        && !kmi.contains(symbol)
                    {
                        outside.push(symbol.to_string());
                    }
                    Some((export.crc.clone(), KERNEL.to_string()))
                } else if let Some((crc, owner)) = mod_exports.get(symbol) {
                    crc.clone()
                        .map(|crc| (crc, owner.clone()))
                        .or(Some((String::new(), owner.clone())))
                } else {
                    if let Some((_, owner)) = self.all_exports.get(symbol) {
                        not_loaded.push(ProviderSymbol {
                            symbol: symbol.to_string(),
                            module: owner.clone(),
                        });
                    } else if let Some((_, owner)) = self
                        .blocked_exports
                        .get(symbol)
                        .filter(|_| reference.complete)
                    {
                        provider_blocked.push(ProviderSymbol {
                            symbol: symbol.to_string(),
                            module: owner.clone(),
                        });
                    } else if reference.complete {
                        missing.push(symbol.to_string());
                    } else {
                        undetermined.push(symbol.to_string());
                    }
                    None
                };
            if let (Some((actual, provider)), Some(expected)) = (provider_crc, wanted.get(symbol))
                && !actual.is_empty()
                && actual != *expected
            {
                crc.push(CrcChange {
                    symbol: symbol.to_string(),
                    expected: expected.to_string(),
                    actual,
                    provider,
                });
            }
        }
        if !missing.is_empty() {
            issues.push(Issue::MissingSymbols { symbols: missing });
        }
        if !not_loaded.is_empty() {
            issues.push(Issue::ProviderNotLoaded {
                symbols: not_loaded,
            });
        }
        if !provider_blocked.is_empty() {
            issues.push(Issue::ProviderBlocked {
                symbols: provider_blocked,
            });
        }
        if !crc.is_empty() {
            issues.push(Issue::CrcMismatch {
                symbols: crc,
                forced: force,
            });
        }
        if !missing_deps.is_empty() {
            issues.push(Issue::MissingDeps { deps: missing_deps });
        }
        if !failed_deps.is_empty() {
            issues.push(Issue::DependencyFailed { deps: failed_deps });
        }
        let mut duplicates = Vec::new();
        for symbol in info.exported.keys() {
            if reference.complete && reference.exports.contains_key(symbol) {
                duplicates.push(DuplicateExport {
                    symbol: symbol.clone(),
                    owner: KERNEL.to_string(),
                    order_dependent: false,
                });
            } else if let Some((_, owner)) = mod_exports.get(symbol)
                && *owner != module.name
            {
                let order_dependent = self.parallel
                    && self
                        .loaded
                        .get(owner)
                        .is_some_and(|other| self.parallel_loaded.contains(other));
                duplicates.push(DuplicateExport {
                    symbol: symbol.clone(),
                    owner: owner.clone(),
                    order_dependent,
                });
            }
        }
        if !duplicates.is_empty() {
            issues.push(Issue::DuplicateExports {
                symbols: duplicates,
            });
        }
        let vermagic = info.modinfo_value("vermagic").map(str::to_string);
        if let Some(kernel) = &reference.vermagic {
            let module_magic = vermagic.clone().unwrap_or_default();
            let same = if info.versions.is_empty() {
                module_magic == *kernel
            } else {
                let tail = |text: &str| text.split_once(' ').map(|(_, rest)| rest.to_string());
                tail(&module_magic).is_some() && tail(&module_magic) == tail(kernel)
            };
            if !same {
                issues.push(Issue::VermagicMismatch {
                    module: module_magic,
                    kernel: kernel.clone(),
                    forced: force,
                });
            }
        }
        if let Some(builtin) = &reference.builtin {
            let stem = modules::module_name(&module.file);
            if builtin.contains(&module.name) || builtin.contains(&stem) {
                issues.push(Issue::BuiltinName {
                    name: module.name.clone(),
                });
            }
        }
        let status = if issues.iter().any(|i| !i.forced()) {
            ModuleStatus::Fail
        } else if issues.is_empty() {
            ModuleStatus::Pass
        } else {
            ModuleStatus::ForcedPass
        };
        ModuleResult {
            partition: module.partition.clone(),
            file: module.file.clone(),
            name: module.name.clone(),
            role,
            load_order: None,
            blocklisted: self.blocklist.contains(&module.name),
            blocked: false,
            signed: info.signed,
            vermagic,
            shadowed_by: self
                .loaded
                .get(&module.name)
                .filter(|other| **other != idx)
                .map(|other| format!("{}/{}", self.flat[*other].partition, self.flat[*other].file)),
            status,
            issues,
            undetermined,
            outside_kmi: outside,
        }
    }

    fn blocked_result(&self, idx: usize, role: Role) -> ModuleResult {
        let module = self.flat[idx];
        ModuleResult {
            partition: module.partition.clone(),
            file: module.file.clone(),
            name: module.name.clone(),
            role,
            load_order: None,
            blocklisted: self.blocklist.contains(&module.name),
            blocked: true,
            signed: module.info.signed,
            vermagic: module.info.modinfo_value("vermagic").map(str::to_string),
            shadowed_by: None,
            status: ModuleStatus::Blocked,
            issues: Vec::new(),
            undetermined: Vec::new(),
            outside_kmi: Vec::new(),
        }
    }

    fn load(&mut self, idx: usize) {
        if self.results[idx].is_some() || !self.in_progress.insert(idx) {
            return;
        }
        let module = self.flat[idx];
        let part = self.part_of[idx];
        let softdep = self.softdeps.get(&module.name).cloned();
        for pre in softdep.iter().flat_map(|(pre, _)| pre) {
            if let Some(found) = self
                .by_name
                .get(pre.as_str())
                .and_then(|f| f.first())
                .copied()
            {
                self.load(found);
            }
        }
        let deps = self.deps_of(idx, self.dep_context);
        let mut missing_deps = Vec::new();
        let mut failed_deps = Vec::new();
        for dep in deps.iter().rev() {
            match self.resolve_file(dep, part) {
                Some(found) if found != idx => {
                    self.load(found);
                    let failed = self.results[found]
                        .as_ref()
                        .is_some_and(|r| r.status == ModuleStatus::Fail);
                    if failed {
                        failed_deps.push(dep.clone());
                    }
                }
                Some(_) => {}
                None => missing_deps.push(dep.clone()),
            }
        }
        failed_deps.reverse();
        missing_deps.reverse();
        let role = if self.listed.contains(&idx) {
            Role::Listed
        } else {
            Role::Dependency
        };
        let mut result = if self.blocked.contains(&module.name) {
            self.blocked_result(idx, role)
        } else {
            self.evaluate(idx, role, &self.provided.clone(), missing_deps, failed_deps)
        };
        if !result.blocked && result.status != ModuleStatus::Fail && result.shadowed_by.is_none() {
            self.loaded.insert(module.name.clone(), idx);
            if self.parallel {
                self.parallel_loaded.insert(idx);
            }
            for (symbol, crc) in &module.info.exported {
                self.provided
                    .entry(symbol.clone())
                    .or_insert((crc.clone(), module.name.clone()));
            }
        }
        if result.shadowed_by.is_none() {
            result.load_order = Some(self.order);
            self.order += 1;
        }
        self.results[idx] = Some(result);
        self.in_progress.remove(&idx);
        let mut deferring = false;
        for post in softdep.iter().flat_map(|(_, post)| post) {
            if let Some(found) = self
                .by_name
                .get(post.as_str())
                .and_then(|f| f.first())
                .copied()
            {
                deferring |= self.in_progress.contains(&found);
                if deferring {
                    self.deferred.push_back(found);
                } else {
                    self.load(found);
                }
            }
        }
        if self.in_progress.is_empty() {
            while let Some(found) = self.deferred.pop_front() {
                self.load(found);
            }
        }
    }

    fn closure(&self, idx: usize, seen: &mut BTreeSet<usize>) {
        for dep in self.deps_of(idx, None) {
            if let Some(found) = self.resolve_file(&dep, self.part_of[idx])
                && seen.insert(found)
            {
                self.closure(found, seen);
            }
        }
    }

    fn run(&mut self) {
        let plan = self.stage_plan();
        self.dep_context = self.partition_index(FIRST_STAGE_PARTITION);
        for idx in plan.first {
            self.load(idx);
        }
        for (position, (idx, context)) in plan.second.into_iter().enumerate() {
            self.dep_context = context;
            self.load(idx);
            if position == 0 {
                self.parallel = true;
                self.first_module_failed = self.results[idx]
                    .as_ref()
                    .is_some_and(ModuleResult::counts_as_failure);
            }
        }
        self.dep_context = None;
        self.filtered = plan.filtered;
        for idx in 0..self.flat.len() {
            if self.results[idx].is_some() {
                continue;
            }
            let mut seen = BTreeSet::new();
            seen.insert(idx);
            self.closure(idx, &mut seen);
            seen.remove(&idx);
            let mut exports = self.provided.clone();
            let mut missing_deps = Vec::new();
            for dep in self.deps_of(idx, None) {
                if self.resolve_file(&dep, self.part_of[idx]).is_none() {
                    missing_deps.push(dep);
                }
            }
            for other in seen {
                let module = self.flat[other];
                if self.loaded.get(&module.name) == Some(&other)
                    || self.blocked.contains(&module.name)
                {
                    continue;
                }
                for (symbol, crc) in &module.info.exported {
                    exports
                        .entry(symbol.clone())
                        .or_insert((crc.clone(), module.name.clone()));
                }
            }
            let role = if self.flat[idx].partition == GKI_PARTITION
                && self.system_load == SystemDlkmLoad::Dependencies
            {
                Role::NotLoaded
            } else {
                Role::Unlisted
            };
            let result = if self.blocked.contains(&self.flat[idx].name) {
                self.blocked_result(idx, role)
            } else {
                self.evaluate(idx, role, &exports, missing_deps, Vec::new())
            };
            self.results[idx] = Some(result);
        }
    }
}

fn export_conflicts(modules: &[ModuleResult]) -> Vec<ExportConflict> {
    let mut grouped: BTreeMap<String, ExportConflict> = BTreeMap::new();
    for module in modules.iter().filter(|m| m.role != Role::NotLoaded) {
        for issue in &module.issues {
            let Issue::DuplicateExports { symbols } = issue else {
                continue;
            };
            for dup in symbols.iter().filter(|d| d.owner != KERNEL) {
                let owner = modules.iter().find(|m| {
                    m.name == dup.owner
                        && m.load_order.is_some()
                        && m.shadowed_by.is_none()
                        && m.status != ModuleStatus::Fail
                });
                let entry = grouped
                    .entry(dup.symbol.clone())
                    .or_insert_with(|| ExportConflict {
                        symbol: dup.symbol.clone(),
                        modules: owner.map(ModuleResult::key).into_iter().collect(),
                        order_dependent: false,
                    });
                entry.modules.push(module.key());
                entry.order_dependent |= dup.order_dependent;
            }
        }
    }
    grouped.into_values().collect()
}

fn top_symbols(counts: BTreeMap<String, usize>) -> Vec<SymbolCount> {
    let mut list: Vec<SymbolCount> = counts
        .into_iter()
        .map(|(symbol, modules)| SymbolCount { symbol, modules })
        .collect();
    list.sort_by(|a, b| {
        b.modules
            .cmp(&a.modules)
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    list.truncate(TOP_SYMBOLS);
    list
}

fn symbol_view(
    set: &LoadedSet,
    reference: &Reference,
    not_loaded: &BTreeSet<String>,
) -> SymbolView {
    let skipped = |module: &LoadedModule| {
        reference.kernel_blocklist.contains(&module.name)
            || not_loaded.contains(&format!("{}/{}", module.partition, module.file))
    };
    let mut available: ModuleExports = BTreeMap::new();
    for partition in &set.partitions {
        for module in &partition.modules {
            if skipped(module) {
                continue;
            }
            for (symbol, crc) in &module.info.exported {
                available
                    .entry(symbol.clone())
                    .or_insert((crc.clone(), module.name.clone()));
            }
        }
    }
    let mut view = SymbolView {
        assumption: "every export of every module in the set that the kernel blocklist does not block and that the load model loads at all (not the system_dlkm modules without a vendor dependent, not the copies shadowed by an already loaded module of the same name) is available, whatever the load order or load failures",
        modules_with_missing_symbols: 0,
        modules_with_crc_mismatch: 0,
        by_partition: BTreeMap::new(),
        missing_symbols: Vec::new(),
        crc_mismatch_symbols: Vec::new(),
    };
    let mut missing_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut crc_counts: BTreeMap<String, usize> = BTreeMap::new();
    for partition in &set.partitions {
        let affected = view.by_partition.entry(partition.name.clone()).or_default();
        for module in &partition.modules {
            if skipped(module) {
                continue;
            }
            let info = &module.info;
            let wanted: BTreeMap<&str, &str> = info
                .versions
                .iter()
                .map(|(name, crc)| (name.as_str(), crc.as_str()))
                .collect();
            let mut needed: BTreeSet<&str> = info.undefined.iter().map(String::as_str).collect();
            needed.extend(wanted.keys().copied());
            let (mut missing, mut mismatched) = (false, false);
            for symbol in needed {
                let provided = reference
                    .exports
                    .get(symbol)
                    .map(|e| Some(e.crc.clone()))
                    .or_else(|| available.get(symbol).map(|(crc, _)| crc.clone()));
                match provided {
                    None => {
                        if reference.complete {
                            missing = true;
                            *missing_counts.entry(symbol.to_string()).or_default() += 1;
                        }
                    }
                    Some(Some(crc)) => {
                        if wanted
                            .get(symbol)
                            .is_some_and(|expected| **expected != *crc)
                        {
                            mismatched = true;
                            *crc_counts.entry(symbol.to_string()).or_default() += 1;
                        }
                    }
                    Some(None) => {}
                }
            }
            affected.missing_symbols += usize::from(missing);
            affected.crc_mismatch += usize::from(mismatched);
        }
    }
    view.modules_with_missing_symbols = view.by_partition.values().map(|a| a.missing_symbols).sum();
    view.modules_with_crc_mismatch = view.by_partition.values().map(|a| a.crc_mismatch).sum();
    view.missing_symbols = top_symbols(missing_counts);
    view.crc_mismatch_symbols = top_symbols(crc_counts);
    view
}

pub fn run(set: &LoadedSet, reference: &Reference, options: Options) -> Result<StaticReport> {
    let matches = check_matches(&set.meta, reference, options)?;
    let mut sim = Sim::new(set, reference);
    let load_list_missing = sim.missing_load_entries();
    sim.run();
    let first_module_failed = sim.first_module_failed;
    let system_load = sim.system_load;
    let (system_filtered, vendor_filtered): (Vec<String>, Vec<String>) = sim
        .filtered
        .iter()
        .map(|idx| format!("{}/{}", sim.flat[*idx].partition, sim.flat[*idx].file))
        .partition(|key| key.starts_with(&format!("{GKI_PARTITION}/")));
    let mut modules: Vec<ModuleResult> = sim.results.into_iter().flatten().collect();
    let part_rank = |name: &str| {
        PARTITIONS
            .iter()
            .position(|p| *p == name)
            .unwrap_or(usize::MAX)
    };
    modules.sort_by(|a, b| {
        (part_rank(&a.partition), &a.file).cmp(&(part_rank(&b.partition), &b.file))
    });

    let mut partitions = Vec::new();
    for partition in &set.partitions {
        let mut summary = PartitionSummary {
            partition: partition.name.clone(),
            modules: 0,
            listed: 0,
            passed: 0,
            failed: 0,
            forced_pass: 0,
            blocked: 0,
            shadowed: 0,
            not_loaded: 0,
            reasons: BTreeMap::new(),
        };
        for module in modules.iter().filter(|m| m.partition == partition.name) {
            summary.modules += 1;
            summary.listed += usize::from(module.role == Role::Listed);
            summary.shadowed += usize::from(module.shadowed_by.is_some());
            if module.role == Role::NotLoaded {
                summary.not_loaded += 1;
                continue;
            }
            match module.status {
                ModuleStatus::Pass => summary.passed += 1,
                ModuleStatus::Fail if module.shadowed_by.is_some() => {}
                ModuleStatus::Fail => summary.failed += 1,
                ModuleStatus::ForcedPass => summary.forced_pass += 1,
                ModuleStatus::Blocked => summary.blocked += 1,
            }
            let ignored = module.status == ModuleStatus::Fail && module.shadowed_by.is_some();
            let labels: BTreeSet<&str> = module
                .issues
                .iter()
                .filter(|_| !ignored)
                .map(Issue::label)
                .collect();
            for label in labels {
                *summary.reasons.entry(label.to_string()).or_default() += 1;
            }
        }
        partitions.push(summary);
    }

    let mut missing_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut crc_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut outside: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for module in modules.iter().filter(|m| m.role != Role::NotLoaded) {
        for issue in module
            .issues
            .iter()
            .filter(|_| module.status != ModuleStatus::Fail || module.shadowed_by.is_none())
        {
            match issue {
                Issue::MissingSymbols { symbols } => {
                    for symbol in symbols {
                        *missing_counts.entry(symbol.clone()).or_default() += 1;
                    }
                }
                Issue::CrcMismatch { symbols, .. } => {
                    for change in symbols {
                        *crc_counts.entry(change.symbol.clone()).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
        for symbol in module.outside_kmi.iter().chain(&module.undetermined) {
            outside
                .entry(symbol.clone())
                .or_default()
                .push(module.key());
        }
    }
    let not_loaded: BTreeSet<String> = modules
        .iter()
        .filter(|m| m.role == Role::NotLoaded || m.shadowed_by.is_some())
        .map(ModuleResult::key)
        .collect();
    let export_conflicts = export_conflicts(&modules);
    let outside_kmi_judgeable = reference.kmi_symbols.is_some() || !reference.complete;
    let signed = modules.iter().filter(|m| m.signed).count();
    let note = match reference.protected_exports {
        ProtectedExports::Deleted => "this build deleted the protected exports list, so unsigned or foreign-signed modules are not rejected for exporting or using protected symbols".to_string(),
        ProtectedExports::Kept => "the protected exports list is kept in this build: whether unsigned modules are rejected for protected exports is NOT checked".to_string(),
        ProtectedExports::Absent => "this kernel branch has no protected exports list in its source tree: nothing to delete or check".to_string(),
        ProtectedExports::Unknown => "the reference does not say whether the protected exports list is kept: not checked".to_string(),
    };
    let mut notes = reference.notes.clone();
    notes.push(match system_load {
        SystemDlkmLoad::Dependencies => format!(
            "load model, system_dlkm by dependency (Qualcomm vendor_modprobe.sh; chosen because the {SECOND_STAGE_PARTITION} modules.dep lists {GKI_PARTITION} modules): the {FIRST_STAGE_PARTITION} modules.load first (first-stage init), then the {SECOND_STAGE_PARTITION} modules.load minus the names in that directory's modules.blocklist, each module after its softdep pre modules and the dependencies of the {SECOND_STAGE_PARTITION} modules.dep (matched by file name across partitions, the module's own partition first); the {GKI_PARTITION} modules.load is not loaded: a {GKI_PARTITION} module loads only when a vendor module depends on it, the others are reported as not loaded (no vendor dependent) and are not failures; a module whose name is already loaded is skipped and reported as shadowed; after the first {SECOND_STAGE_PARTITION} module the real device loads the rest in parallel, so the simulation follows modules.load order and a symbol exported by two loaded modules is reported as an export conflict"
        ),
        SystemDlkmLoad::List => format!(
            "load model, system_dlkm by list (Qualcomm system_dlkm_modprobe.sh, then vendor_modprobe.sh; chosen because the {SECOND_STAGE_PARTITION} modules.dep lists no {GKI_PARTITION} module, so vendor modules could not get their GKI dependencies from it): the {FIRST_STAGE_PARTITION} modules.load first (first-stage init), then the {GKI_PARTITION} modules.load minus the names in {SECOND_STAGE_PARTITION}'s {}, then the {SECOND_STAGE_PARTITION} modules.load minus the names in that directory's modules.blocklist, each module after its softdep pre modules and its modules.dep dependencies; a module whose name is already loaded is skipped and reported as shadowed, so a vendor module with the name of a {GKI_PARTITION} module loads only when that blocklist names it; a symbol exported by two loaded modules is reported as an export conflict",
            modules::SYSTEM_BLOCKLIST_FILE
        ),
    });
    let not_loaded_count = modules.iter().filter(|m| m.role == Role::NotLoaded).count();
    if not_loaded_count > 0 {
        notes.push(format!(
            "{not_loaded_count} {GKI_PARTITION} modules are not loaded (no vendor dependent); they are listed with role not-loaded and counted in neither the pass nor the fail columns"
        ));
    }
    if !system_filtered.is_empty() {
        notes.push(format!(
            "{} modules.load entries of {GKI_PARTITION} are filtered out by {SECOND_STAGE_PARTITION}'s {} and not loaded unless something depends on them: {}",
            system_filtered.len(),
            modules::SYSTEM_BLOCKLIST_FILE,
            system_filtered.join(", ")
        ));
    }
    if !vendor_filtered.is_empty() {
        notes.push(format!(
            "{} modules.load entries of {SECOND_STAGE_PARTITION} are filtered out by modules.blocklist and not loaded unless something depends on them: {}",
            vendor_filtered.len(),
            vendor_filtered.join(", ")
        ));
    }
    if first_module_failed {
        notes.push("the first module of the second-stage modules.load fails: vendor_modprobe.sh would give up on this directory and load none of the others".to_string());
    }
    if !export_conflicts.is_empty() {
        notes.push(format!(
            "{} symbols are exported by two modules that both load; the one loaded later is refused, and for modules after the first of the second stage which one that is depends on the parallel load order of the real device",
            export_conflicts.len()
        ));
    }
    if reference.ignores_versions() {
        notes.push("an unsafe key of this build has the effect module_versions_ignored: CRC and vermagic mismatches are reported as forced-pass".to_string());
    }
    if reference
        .unsafe_effects
        .contains(&Effect::ModuleSignaturesInvalid)
    {
        notes.push("an unsafe key of this build has the effect module_signatures_invalid: the kernel treats every module signature as invalid, so all modules count as unsigned on the device".to_string());
    }
    for (partition, entries) in &load_list_missing {
        notes.push(format!(
            "{partition}: {} modules.load entries have no module file: {}",
            entries.len(),
            entries.join(", ")
        ));
    }
    if !reference.kernel_blocklist.is_empty() {
        let blocked = modules.iter().filter(|m| m.blocked).count();
        let unmatched: Vec<&str> = reference
            .kernel_blocklist
            .iter()
            .filter(|name| !modules.iter().any(|m| &m.name == *name))
            .map(String::as_str)
            .collect();
        notes.push(format!(
            "kernel blocklist ({} names): {blocked} modules are blocked, as the kernel's load_module() does for a blacklisted name: the load call succeeds but nothing is loaded, so they are neither checked nor provide exports; modules that need their symbols can only get them from the kernel{}",
            reference.kernel_blocklist.len(),
            if unmatched.is_empty() {
                String::new()
            } else {
                format!("; names that match no module of the set: {}", unmatched.join(", "))
            }
        ));
    }
    if modules.iter().any(|m| m.blocklisted) {
        notes.push(
            "modules in modules.blocklist are checked like all others and marked blocklisted"
                .to_string(),
        );
    }
    let failed_listed = modules
        .iter()
        .any(|m| m.role == Role::Listed && m.counts_as_failure());
    Ok(StaticReport {
        module_set: set.meta.name.clone(),
        reference: reference.info(),
        matches,
        partitions,
        modules,
        top_missing_symbols: top_symbols(missing_counts),
        top_crc_mismatch_symbols: top_symbols(crc_counts),
        outside_kmi: outside
            .into_iter()
            .map(|(symbol, modules)| OutsideSymbol { symbol, modules })
            .collect(),
        outside_kmi_judgeable,
        symbol_view: symbol_view(set, reference, &not_loaded),
        export_conflicts,
        system_dlkm_load: system_load,
        signatures: SignatureSummary {
            signed,
            unsigned: set
                .partitions
                .iter()
                .map(|p| p.modules.len())
                .sum::<usize>()
                - signed,
            note,
        },
        load_list_missing,
        notes,
        passed: !failed_listed,
        exit_code: if failed_listed { EXIT_VERIFY } else { EXIT_OK },
    })
}

/// The modules modprobe has loaded before the stock module `name` (by
/// module name): its dependency closure in the `modules.dep` of its own
/// partition (dependencies matched by file name across partitions, the
/// same partition first, `depends=` when a module has no entry), plus, for a
/// module outside vendor_boot, the vendor_boot `modules.load` and its
/// closure (first-stage init loads it first), plus the system_dlkm modules
/// of its `modules.load` when system_dlkm loads by list (the GKI modules are
/// then loaded before vendor_dlkm). Empty when the set has no module `name`.
pub fn provider_scope(set: &LoadedSet, name: &str) -> BTreeSet<String> {
    let all: Vec<(usize, &LoadedModule)> = set
        .partitions
        .iter()
        .enumerate()
        .flat_map(|(index, p)| p.modules.iter().map(move |m| (index, m)))
        .collect();
    let resolve = |file: &str, prefer: usize| -> Option<(usize, &LoadedModule)> {
        let file = modules::file_name(file);
        let candidates: Vec<&(usize, &LoadedModule)> =
            all.iter().filter(|(_, m)| m.file == file).collect();
        candidates
            .iter()
            .find(|(index, _)| *index == prefer)
            .or(candidates.first())
            .map(|found| **found)
    };
    let deps_of = |index: usize, module: &LoadedModule| -> Vec<String> {
        if let Some(deps) = set.partitions[index].lists.dependencies.get(&module.file) {
            return deps.to_vec();
        }
        module
            .info
            .depends()
            .iter()
            .map(|dep| {
                let key = modules::module_name(dep);
                all.iter().find(|(_, m)| m.name == key).map_or_else(
                    || format!("{dep}{}", modules::MODULE_SUFFIX),
                    |(_, m)| m.file.clone(),
                )
            })
            .collect()
    };
    let mut scope = BTreeSet::new();
    let Some(&(start_index, start)) = all
        .iter()
        .filter(|(_, m)| m.name == name)
        .find(|(index, _)| set.partitions[*index].name == SECOND_STAGE_PARTITION)
        .or_else(|| all.iter().find(|(_, m)| m.name == name))
    else {
        return scope;
    };
    let mut stack = vec![(start_index, start)];
    let mut seen: BTreeSet<(usize, String)> = BTreeSet::new();
    // First-stage init loads the vendor_boot modules.load before any
    // later-stage module: its vendor_dlkm modules.dep does not list them.
    if let Some(first) = set
        .partitions
        .iter()
        .position(|p| p.name == FIRST_STAGE_PARTITION)
        .filter(|first| *first != start_index)
    {
        for entry in &set.partitions[first].lists.load {
            if let Some((found_index, found)) = resolve(entry, first)
                && seen.insert((found_index, found.file.clone()))
            {
                scope.insert(found.name.clone());
                stack.push((found_index, found));
            }
        }
    }
    while let Some((index, module)) = stack.pop() {
        for dep in deps_of(index, module) {
            if let Some((found_index, found)) = resolve(&dep, index)
                && seen.insert((found_index, found.file.clone()))
            {
                scope.insert(found.name.clone());
                stack.push((found_index, found));
            }
        }
    }
    let vendor = set
        .partitions
        .iter()
        .find(|p| p.name == SECOND_STAGE_PARTITION);
    let only_system = |file: &str| {
        let found: Vec<_> = all.iter().filter(|(_, m)| m.file == file).collect();
        !found.is_empty() && found.iter().all(|(_, m)| m.partition == GKI_PARTITION)
    };
    let by_list = vendor.is_none_or(|v| !v.lists.dependencies.references().any(only_system));
    if by_list && let Some(system) = set.partitions.iter().find(|p| p.name == GKI_PARTITION) {
        for entry in &system.lists.load {
            let file = modules::file_name(entry);
            if let Some(module) = system.modules.iter().find(|m| m.file == file) {
                scope.insert(module.name.clone());
            }
        }
    }
    scope
}

/// The set with the modules named in `replacements` (by module name, all
/// copies) parsed from the replacement images instead.
/// The set with the replacements swapped in. A replacement whose name is
/// not a module of the set is an error: it would otherwise be ignored and
/// the comparison would pass without having swapped anything.
pub fn swap_set(set: &LoadedSet, replacements: &BTreeMap<String, ModuleInfo>) -> Result<LoadedSet> {
    let unknown: Vec<&str> = replacements
        .keys()
        .filter(|name| {
            !set.partitions
                .iter()
                .flat_map(|p| &p.modules)
                .any(|m| &m.name == *name)
        })
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(ConfigError::new(format!(
            "--swap: {} not in module set {}",
            unknown.join(", "),
            set.meta.name
        ))
        .into());
    }
    let mut swapped = set.clone();
    for partition in &mut swapped.partitions {
        for module in &mut partition.modules {
            if let Some(info) = replacements.get(&module.name) {
                module.info = info.clone();
            }
        }
    }
    Ok(swapped)
}

/// `verify static --swap`: the set simulated as it is and with the
/// replacements.
#[derive(Debug, Clone, Serialize)]
pub struct SwapComparison {
    pub members: Vec<String>,
    /// Members (by partition/file) that would fail with the replacements.
    pub member_failures: Vec<String>,
    /// Modules outside the group whose result differs.
    pub changed: Vec<String>,
    pub passed: bool,
}

fn conclusion(module: &ModuleResult) -> String {
    let labels: BTreeSet<&str> = module.issues.iter().map(Issue::label).collect();
    format!(
        "{:?}/{:?}{}{}",
        module.status,
        module.role,
        module
            .shadowed_by
            .as_ref()
            .map_or_else(String::new, |s| format!(" shadowed by {s}")),
        if labels.is_empty() {
            String::new()
        } else {
            format!(" [{}]", labels.into_iter().collect::<Vec<_>>().join(","))
        }
    )
}

/// Judges a swap: no member fails with the replacements, and every module
/// outside the group has the same result in both runs.
pub fn compare_swap(
    before: &StaticReport,
    after: &StaticReport,
    members: &BTreeSet<String>,
) -> SwapComparison {
    let mut member_failures = Vec::new();
    let mut changed = Vec::new();
    let before_by_key: BTreeMap<String, &ModuleResult> =
        before.modules.iter().map(|m| (m.key(), m)).collect();
    for module in &after.modules {
        if members.contains(&module.name) {
            if module.counts_as_failure() {
                member_failures.push(format!("{}: {}", module.key(), conclusion(module)));
            }
            continue;
        }
        let now = conclusion(module);
        match before_by_key.get(&module.key()) {
            Some(was) if conclusion(was) == now => {}
            Some(was) => changed.push(format!("{}: {} -> {now}", module.key(), conclusion(was))),
            None => changed.push(format!("{}: new in the swapped run", module.key())),
        }
    }
    SwapComparison {
        members: members.iter().cloned().collect(),
        passed: member_failures.is_empty() && changed.is_empty(),
        member_failures,
        changed,
    }
}

pub fn report_path(dist: &Path, module_set: &str) -> PathBuf {
    dist.join(REPORT_DIR)
        .join(format!("static-{module_set}.json"))
}

pub fn write_report(dist: &Path, report: &StaticReport) -> Result<PathBuf> {
    let path = report_path(dist, &report.module_set);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(&path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

/// The effects of the unsafe keys a build.json records, checked as
/// `lunar package` checks them. A build that lists unsafe keys without
/// effects, an effect this lunar does not know, or effects that are not
/// the union of the keys' was not made by this lunar: verify refuses to
/// guess what it does.
fn recorded_effects(record: &serde_json::Value) -> Result<Vec<Effect>> {
    fn field<T: serde::de::DeserializeOwned + Default>(
        record: &serde_json::Value,
        name: &str,
    ) -> Result<T> {
        // Only a missing field defaults, as in the record that `lunar
        // package` reads; an explicit null is another type.
        match record.get(name) {
            None => Ok(T::default()),
            Some(value) => serde_json::from_value(value.clone()).with_context(|| {
                format!("build.json: {name} is not what this lunar writes; build again")
            }),
        }
    }
    let names: Vec<String> = field(record, "unsafe")?;
    let effects: Vec<String> = field(record, "unsafe_effects")?;
    let keys: Vec<crate::plugin::keys::UnsafeKey> = field(record, "unsafe_keys")?;
    let problems = crate::plugin::keys::record_problems(&names, &effects, &keys);
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(effects.iter().filter_map(|e| Effect::parse(e)).collect())
}

#[cfg(test)]
mod tests {
    fn fixture_project() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
    }

    use super::*;
    use crate::device::modules::{Dependencies, parse_blocklist, parse_load, parse_softdep};
    use crate::device::moduleset::PartitionMeta;
    use crate::infra::remote::FixtureFetcher;
    use crate::kmi::modcheck::synth::{Synthetic, build};

    const MAGIC: &str = "SMP preempt mod_unload modversions aarch64";

    fn kernel_magic() -> String {
        format!("6.1.138-android14-11-lunar-1 {MAGIC}")
    }

    #[test]
    fn verify_reads_the_effects_of_unsafe_keys_and_refuses_what_it_cannot_trust() {
        use serde_json::json;
        let effects = |record: serde_json::Value| recorded_effects(&record);
        assert!(effects(json!({})).unwrap().is_empty());
        let both = json!(["module_versions_ignored", "module_signatures_invalid"]);
        let key = |name: &str| {
            json!({
                "key": name, "suffix": "forceload", "effects": both,
                "selects": ["core/force_module_load"], "plugin": "force-module-load",
                "from": "vendor:lunar", "commit": null,
            })
        };
        let good = json!({
            "unsafe": ["force_module_load"],
            "unsafe_effects": both,
            "unsafe_keys": [key("force_module_load")],
        });
        assert_eq!(
            effects(good).unwrap(),
            [
                Effect::ModuleVersionsIgnored,
                Effect::ModuleSignaturesInvalid
            ]
        );
        for (record, message) in [
            // An older lunar wrote only the names.
            (json!({"unsafe": ["force_module_load"]}), "older lunar"),
            (
                json!({"unsafe": ["x"], "unsafe_effects": ["other"]}),
                "does not know",
            ),
            (
                json!({"unsafe": ["x"], "unsafe_effects": []}),
                "no unsafe_effects",
            ),
            // Effects without any key: package would make an ordinary zip.
            (
                json!({"unsafe_effects": ["module_versions_ignored"]}),
                "not the union",
            ),
            (
                json!({"unsafe": ["x"], "unsafe_effects": both, "unsafe_keys": "x"}),
                "unsafe_keys is not what this lunar writes",
            ),
            (
                json!({"unsafe_keys": null}),
                "unsafe_keys is not what this lunar writes",
            ),
            // The union the package does not read disagrees with the keys.
            (
                json!({
                    "unsafe": ["x"],
                    "unsafe_effects": ["module_signatures_invalid"],
                    "unsafe_keys": [key("x")],
                }),
                "not the union",
            ),
        ] {
            let err = effects(record).unwrap_err();
            assert!(format!("{err:#}").contains(message), "{err:#}");
        }
    }

    fn module(partition: &str, file: &str, tweak: impl FnOnce(&mut Synthetic)) -> LoadedModule {
        let name = file.trim_end_matches(".ko").to_string();
        let mut spec = Synthetic {
            modinfo: vec![],
            ..Synthetic::default()
        };
        spec.modinfo = vec![
            Box::leak(format!("name={name}").into_boxed_str()),
            Box::leak(format!("vermagic={}", kernel_magic()).into_boxed_str()),
            "depends=",
        ];
        tweak(&mut spec);
        LoadedModule {
            partition: partition.to_string(),
            file: file.to_string(),
            name: modules::module_name(&name),
            info: modcheck::parse_module(&build(&spec)).unwrap(),
        }
    }

    fn partition(
        name: &str,
        mods: Vec<LoadedModule>,
        load: &str,
        dep: &str,
        extra: &[(&str, &str)],
    ) -> LoadedPartition {
        let mut lists = ModuleLists {
            load: parse_load(load),
            dependencies: Dependencies::parse(dep),
            ..ModuleLists::default()
        };
        for (file, text) in extra {
            match *file {
                "softdep" => lists.softdeps = parse_softdep(text),
                "blocklist" => lists.blocklist = parse_blocklist(text),
                "system_blocklist" => lists.system_blocklist = parse_blocklist(text),
                _ => panic!(),
            }
        }
        LoadedPartition {
            name: name.to_string(),
            modules: mods,
            lists,
        }
    }

    fn set(partitions: Vec<LoadedPartition>) -> LoadedSet {
        LoadedSet {
            meta: ModuleSetMeta {
                name: "demo".into(),
                device: None,
                firmware: None,
                device_source: None,
                firmware_source: None,
                flavor: "gki".into(),
                kernel_release: None,
                kmi: Some("android14-6.1:11".into()),
                extracted_at: String::new(),
                tool_version: String::new(),
                stock_kernel: None,
                boot: None,
                dt: None,
                fingerprint: None,
                fingerprint_source: None,
                ota: None,
                qemu_skip: Vec::new(),
                sources: Vec::new(),
                partitions: partitions
                    .iter()
                    .map(|p| {
                        (
                            p.name.clone(),
                            PartitionMeta {
                                modules: p.modules.len(),
                                load_lines: p.lists.load.len(),
                                release: None,
                                other_releases: Vec::new(),
                                flatten_modules: None,
                                module_sha256: BTreeMap::new(),
                                list_sha256: BTreeMap::new(),
                            },
                        )
                    })
                    .collect(),
            },
            partitions,
        }
    }

    fn reference(exports: &[(&str, &str)]) -> Reference {
        Reference {
            kind: "build",
            label: "test-build".into(),
            exports: exports
                .iter()
                .map(|(name, crc)| {
                    (
                        name.to_string(),
                        Export {
                            crc: kmi::normalize_crc(crc),
                            module: "vmlinux".into(),
                            kind: "EXPORT_SYMBOL".into(),
                            namespace: String::new(),
                        },
                    )
                })
                .collect(),
            complete: true,
            kmi_symbols: None,
            flavor: Some(Flavor::Gki),
            kmi: Some(RefKmi {
                branch: "android14-6.1".into(),
                generation: Some(11),
            }),
            kernel_release: Some("6.1.138-android14-11-lunar-1".into()),
            vermagic: Some(kernel_magic()),
            builtin: Some(BTreeSet::new()),
            kernel_blocklist: BTreeSet::new(),
            kernel_blocklist_sources: BTreeMap::new(),
            unsafe_effects: Vec::new(),
            protected_exports: ProtectedExports::Deleted,
            ignored_module_exports: 0,
            notes: Vec::new(),
            dist: None,
            stg_sha256: None,
        }
    }

    fn result<'a>(report: &'a StaticReport, key: &str) -> &'a ModuleResult {
        report
            .modules
            .iter()
            .find(|m| m.key() == key)
            .unwrap_or_else(|| panic!("{key}"))
    }

    fn uses(symbols: &[(&'static str, u64)]) -> impl FnOnce(&mut Synthetic) {
        let symbols = symbols.to_vec();
        move |spec| {
            spec.undefined = symbols.iter().map(|(n, _)| *n).collect();
            spec.versions = symbols.iter().map(|(n, c)| (*c, *n)).collect();
        }
    }

    #[test]
    fn healthy_set_with_a_cross_partition_dependency_passes() {
        let provider = module("system_dlkm", "b.ko", |s| s.exports = vec![("b_api", 0x77)]);
        let consumer = module("vendor_dlkm", "a.ko", |s| {
            uses(&[("printk", 0x11), ("b_api", 0x77)])(s);
            s.modinfo[2] = "depends=b";
        });
        let set = set(vec![
            partition(
                "vendor_dlkm",
                vec![consumer],
                "a.ko\n",
                "/vendor/lib/modules/a.ko: /system/lib/modules/b.ko\n",
                &[],
            ),
            partition(
                "system_dlkm",
                vec![provider],
                "kernel/x/b.ko\n",
                "kernel/x/b.ko:\n",
                &[],
            ),
        ]);
        let report = run(&set, &reference(&[("printk", "0x11")]), Options::default()).unwrap();
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        assert_eq!(report.exit_code, 0);
        let a = result(&report, "vendor_dlkm/a.ko");
        let b = result(&report, "system_dlkm/b.ko");
        assert_eq!(a.role, Role::Listed);
        assert!(b.load_order < a.load_order, "the dependency loads first");
        assert!(a.issues.is_empty());
        assert_eq!(report.signatures.signed, 2);
    }

    fn swap_world() -> LoadedSet {
        let provider = module("vendor_dlkm", "b.ko", |s| s.exports = vec![("b_api", 0x77)]);
        let consumer = module("vendor_dlkm", "a.ko", |s| {
            uses(&[("printk", 0x11), ("b_api", 0x77)])(s);
            s.modinfo[2] = "depends=b";
        });
        let other = module("vendor_dlkm", "c.ko", |s| uses(&[("printk", 0x11)])(s));
        let gki = module("system_dlkm", "g.ko", |s| s.exports = vec![("g_api", 0x1)]);
        set(vec![
            partition(
                "vendor_dlkm",
                vec![consumer, provider, other],
                "b.ko\na.ko\nc.ko\n",
                "a.ko: b.ko\nb.ko:\nc.ko:\n",
                &[],
            ),
            partition(
                "system_dlkm",
                vec![gki],
                "kernel/g.ko\n",
                "kernel/g.ko:\n",
                &[],
            ),
        ])
    }

    #[test]
    fn provider_scope_is_the_dependency_closure_plus_gki_by_list() {
        let set = swap_world();
        assert_eq!(
            provider_scope(&set, "a"),
            ["b", "g"].map(String::from).into()
        );
        assert_eq!(provider_scope(&set, "c"), ["g"].map(String::from).into());
        assert!(provider_scope(&set, "zz").is_empty());
    }

    #[test]
    fn provider_scope_includes_the_first_stage_load_list() {
        let early = module("vendor_boot", "early.ko", |s| {
            s.exports = vec![("e_api", 0x5)]
        });
        let base = module("vendor_boot", "base.ko", |_| {});
        let idle = module("vendor_boot", "idle.ko", |_| {});
        let late = module("vendor_dlkm", "late.ko", |s| uses(&[("e_api", 0x5)])(s));
        let set = set(vec![
            partition(
                "vendor_boot",
                vec![early, base, idle],
                "early.ko\n",
                "early.ko: base.ko\nbase.ko:\nidle.ko:\n",
                &[],
            ),
            partition("vendor_dlkm", vec![late], "late.ko\n", "late.ko:\n", &[]),
        ]);
        // vendor_dlkm's modules.dep does not list vendor_boot modules.
        assert_eq!(
            provider_scope(&set, "late"),
            ["base", "early"].map(String::from).into()
        );
        // A first-stage module gets only its own closure.
        assert_eq!(
            provider_scope(&set, "early"),
            ["base"].map(String::from).into()
        );
    }

    #[test]
    fn swap_comparison_judges_members_and_the_rest() {
        let set = swap_world();
        let kernel = reference(&[("printk", "0x11")]);
        let before = run(&set, &kernel, Options::default()).unwrap();
        let members: BTreeSet<String> = ["a", "b"].map(String::from).into();
        // Same CRCs: nothing changes.
        let same: BTreeMap<String, ModuleInfo> = set.partitions[0].modules[..2]
            .iter()
            .map(|m| (m.name.clone(), m.info.clone()))
            .collect();
        let after = run(&swap_set(&set, &same).unwrap(), &kernel, Options::default()).unwrap();
        let verdict = compare_swap(&before, &after, &members);
        assert!(verdict.passed, "{verdict:?}");
        // A replacement of b without b_api: member a fails.
        let mut broken = same.clone();
        broken.get_mut("b").unwrap().exported.clear();
        let after = run(
            &swap_set(&set, &broken).unwrap(),
            &kernel,
            Options::default(),
        )
        .unwrap();
        let verdict = compare_swap(&before, &after, &members);
        assert!(!verdict.passed);
        assert_eq!(verdict.member_failures.len(), 1, "{verdict:?}");
        assert!(verdict.changed.is_empty());
        // A replacement of c (outside the group) that changes: reported.
        let mut outside = same;
        let mut c = set.partitions[0].modules[2].info.clone();
        c.versions[0].1 = "0x00000099".to_string();
        outside.insert("c".to_string(), c);
        let after = run(
            &swap_set(&set, &outside).unwrap(),
            &kernel,
            Options::default(),
        )
        .unwrap();
        let verdict = compare_swap(&before, &after, &members);
        assert_eq!(verdict.changed.len(), 1, "{verdict:?}");
        // A replacement the set does not have is refused, alone or next
        // to ones it has.
        let mut unknown = BTreeMap::new();
        unknown.insert(
            "ghost".to_string(),
            set.partitions[0].modules[0].info.clone(),
        );
        let err = swap_set(&set, &unknown).unwrap_err().to_string();
        assert!(err.contains("--swap: ghost not in module set"), "{err}");
        let mut mixed: BTreeMap<String, ModuleInfo> = set.partitions[0].modules[..2]
            .iter()
            .map(|m| (m.name.clone(), m.info.clone()))
            .collect();
        mixed.insert(
            "ghost".to_string(),
            set.partitions[0].modules[0].info.clone(),
        );
        let err = swap_set(&set, &mixed).unwrap_err().to_string();
        assert!(err.contains("--swap: ghost not in module set"), "{err}");
    }

    #[test]
    fn missing_symbols_crc_mismatches_and_missing_dependencies() {
        let bad = module("vendor_boot", "bad.ko", |s| {
            uses(&[("printk", 0x99), ("gone", 0x5), ("kfree", 0x22)])(s);
            s.modinfo[2] = "depends=ghost";
        });
        let set = set(vec![partition(
            "vendor_boot",
            vec![bad],
            "bad.ko\n",
            "/lib/modules/bad.ko: /lib/modules/ghost.ko\n",
            &[],
        )]);
        let report = run(
            &set,
            &reference(&[("printk", "0x11"), ("kfree", "0x22")]),
            Options::default(),
        )
        .unwrap();
        assert!(!report.passed);
        assert_eq!(report.exit_code, 3);
        let m = result(&report, "vendor_boot/bad.ko");
        assert_eq!(m.status, ModuleStatus::Fail);
        assert!(m.issues.contains(&Issue::MissingSymbols {
            symbols: vec!["gone".into()]
        }));
        assert!(m.issues.contains(&Issue::CrcMismatch {
            symbols: vec![CrcChange {
                symbol: "printk".into(),
                expected: "0x00000099".into(),
                actual: "0x00000011".into(),
                provider: "kernel".into(),
            }],
            forced: false,
        }));
        assert!(m.issues.contains(&Issue::MissingDeps {
            deps: vec!["ghost.ko".into()]
        }));
        assert_eq!(report.top_missing_symbols[0].symbol, "gone");
        assert_eq!(report.top_crc_mismatch_symbols[0].symbol, "printk");
        assert_eq!(report.partitions[0].reasons["missing-symbols"], 1);
    }

    #[test]
    fn duplicate_exports_clash_with_the_kernel_and_earlier_modules() {
        let first = module("vendor_boot", "first.ko", |s| {
            s.exports = vec![("shared", 0x1), ("printk", 0x2)]
        });
        let second = module("vendor_boot", "second.ko", |s| {
            s.exports = vec![("shared", 0x1)]
        });
        let set = set(vec![partition(
            "vendor_boot",
            vec![first, second],
            "first.ko\nsecond.ko\n",
            "",
            &[],
        )]);
        let report = run(&set, &reference(&[("printk", "0x2")]), Options::default()).unwrap();
        let first = result(&report, "vendor_boot/first.ko");
        assert_eq!(
            first.issues,
            [Issue::DuplicateExports {
                symbols: vec![DuplicateExport {
                    symbol: "printk".into(),
                    owner: "kernel".into(),
                    order_dependent: false
                }]
            }]
        );
        let second = result(&report, "vendor_boot/second.ko");
        assert!(
            second.issues.is_empty(),
            "the first module failed, so it never exported shared"
        );
    }

    #[test]
    fn duplicate_export_of_a_loaded_module_is_reported_with_its_owner() {
        let first = module("vendor_boot", "first.ko", |s| {
            s.exports = vec![("shared", 0x1)]
        });
        let second = module("vendor_boot", "second.ko", |s| {
            s.exports = vec![("shared", 0x1)]
        });
        let set = set(vec![partition(
            "vendor_boot",
            vec![first, second],
            "first.ko\nsecond.ko\n",
            "",
            &[],
        )]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert!(result(&report, "vendor_boot/first.ko").issues.is_empty());
        assert_eq!(
            result(&report, "vendor_boot/second.ko").issues,
            [Issue::DuplicateExports {
                symbols: vec![DuplicateExport {
                    symbol: "shared".into(),
                    owner: "first".into(),
                    order_dependent: false
                }]
            }]
        );
    }

    #[test]
    fn vermagic_is_compared_after_the_first_space() {
        let fine = module("vendor_boot", "fine.ko", |s| {
            uses(&[("printk", 0x11)])(s);
            s.modinfo[1] =
                "vermagic=6.1.138-android14-11-g123-mi SMP preempt mod_unload modversions aarch64";
        });
        let wrong = module("vendor_boot", "wrong.ko", |s| {
            uses(&[("printk", 0x11)])(s);
            s.modinfo[1] = "vermagic=6.1.138-x SMP mod_unload modversions aarch64";
        });
        let unversioned = module("vendor_boot", "plain.ko", |s| {
            s.modinfo[1] = "vermagic=6.1.138-other SMP preempt mod_unload modversions aarch64";
        });
        let exact = module("vendor_boot", "exact.ko", |_| {});
        let set = set(vec![partition(
            "vendor_boot",
            vec![fine, wrong, unversioned, exact],
            "fine.ko\nwrong.ko\nplain.ko\nexact.ko\n",
            "",
            &[],
        )]);
        let report = run(&set, &reference(&[("printk", "0x11")]), Options::default()).unwrap();
        assert_eq!(
            result(&report, "vendor_boot/fine.ko").status,
            ModuleStatus::Pass
        );
        assert_eq!(
            result(&report, "vendor_boot/exact.ko").status,
            ModuleStatus::Pass
        );
        for file in ["wrong.ko", "plain.ko"] {
            assert!(
                matches!(
                    result(&report, &format!("vendor_boot/{file}")).issues[0],
                    Issue::VermagicMismatch { forced: false, .. }
                ),
                "{file}"
            );
        }
    }

    #[test]
    fn built_in_module_names_collide_with_dashes_and_underscores() {
        let clash = module("vendor_boot", "my_driver.ko", |_| {});
        let set = set(vec![partition(
            "vendor_boot",
            vec![clash],
            "my_driver.ko\n",
            "",
            &[],
        )]);
        let mut reference = reference(&[]);
        reference.builtin = Some(builtin_names(
            "kernel/drivers/x/my-driver.ko\nkernel/y/other.ko\n",
        ));
        let report = run(&set, &reference, Options::default()).unwrap();
        assert_eq!(
            result(&report, "vendor_boot/my_driver.ko").issues,
            [Issue::BuiltinName {
                name: "my_driver".into()
            }]
        );
        assert!(!report.passed);
    }

    #[test]
    fn forced_loading_waives_crc_and_vermagic_but_not_missing_symbols() {
        let skewed = module("vendor_boot", "skewed.ko", |s| {
            uses(&[("printk", 0x99)])(s);
            s.modinfo[1] = "vermagic=6.1.138-x SMP mod_unload modversions aarch64";
        });
        let broken = module("vendor_boot", "broken.ko", uses(&[("gone", 0x1)]));
        let set = set(vec![partition(
            "vendor_boot",
            vec![skewed, broken],
            "skewed.ko\nbroken.ko\n",
            "",
            &[],
        )]);
        let mut reference = reference(&[("printk", "0x11")]);
        reference.unsafe_effects = vec![Effect::ModuleVersionsIgnored];
        let report = run(&set, &reference, Options::default()).unwrap();
        assert_eq!(
            result(&report, "vendor_boot/skewed.ko").status,
            ModuleStatus::ForcedPass
        );
        assert!(
            result(&report, "vendor_boot/skewed.ko")
                .issues
                .iter()
                .all(Issue::forced)
        );
        assert_eq!(
            result(&report, "vendor_boot/broken.ko").status,
            ModuleStatus::Fail
        );
        assert_eq!(report.partitions[0].forced_pass, 1);
        assert!(!report.passed);
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("module_versions_ignored"))
        );
    }

    #[test]
    fn stg_references_cannot_judge_symbols_outside_the_kmi() {
        let user = module(
            "vendor_dlkm",
            "lb.ko",
            uses(&[("printk", 0x11), ("read_swap_cache_async", 0x7)]),
        );
        let set = set(vec![partition(
            "vendor_dlkm",
            vec![user],
            "lb.ko\n",
            "",
            &[],
        )]);
        let mut reference = reference(&[("printk", "0x11")]);
        reference.kind = "stg";
        reference.complete = false;
        reference.vermagic = None;
        reference.builtin = None;
        let report = run(&set, &reference, Options::default()).unwrap();
        assert!(report.passed);
        let lb = result(&report, "vendor_dlkm/lb.ko");
        assert_eq!(lb.status, ModuleStatus::Pass);
        assert_eq!(lb.undetermined, ["read_swap_cache_async"]);
        assert_eq!(report.outside_kmi.len(), 1);
        assert_eq!(report.outside_kmi[0].modules, ["vendor_dlkm/lb.ko"]);
        assert!(report.outside_kmi_judgeable);
    }

    #[test]
    fn symbols_outside_the_kmi_table_are_listed_for_builds() {
        let user = module(
            "vendor_dlkm",
            "lb.ko",
            uses(&[("printk", 0x11), ("vfs_fadvise", 0x7)]),
        );
        let set = set(vec![partition(
            "vendor_dlkm",
            vec![user],
            "lb.ko\n",
            "",
            &[],
        )]);
        let mut reference = reference(&[("printk", "0x11"), ("vfs_fadvise", "0x7")]);
        reference.kmi_symbols = Some(["printk".to_string()].into());
        let report = run(&set, &reference, Options::default()).unwrap();
        assert!(report.passed);
        assert_eq!(
            result(&report, "vendor_dlkm/lb.ko").outside_kmi,
            ["vfs_fadvise"]
        );
    }

    #[test]
    fn unlisted_modules_are_checked_apart_and_do_not_set_the_exit_code() {
        let listed = module("vendor_boot", "listed.ko", |_| {});
        let recovery = module(
            "vendor_boot",
            "recovery.ko",
            uses(&[("gone", 0x1), ("helper", 0x4)]),
        );
        let helper = module("vendor_boot", "helper.ko", |s| {
            s.exports = vec![("helper", 0x4)]
        });
        let set = set(vec![partition(
            "vendor_boot",
            vec![listed, recovery, helper],
            "listed.ko\n",
            "recovery.ko: helper.ko\nhelper.ko:\nlisted.ko:\n",
            &[("blocklist", "blocklist recovery\n")],
        )]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert!(report.passed);
        let recovery = result(&report, "vendor_boot/recovery.ko");
        assert_eq!(recovery.role, Role::Unlisted);
        assert_eq!(recovery.status, ModuleStatus::Fail);
        assert!(recovery.blocklisted);
        assert_eq!(
            recovery.issues,
            [Issue::MissingSymbols {
                symbols: vec!["gone".into()]
            }]
        );
        assert_eq!(
            result(&report, "vendor_boot/helper.ko").role,
            Role::Unlisted
        );
        assert_eq!(report.partitions[0].listed, 1);
    }

    #[test]
    fn a_failing_dependency_stops_its_dependents() {
        let base = module("vendor_boot", "base.ko", |s| {
            uses(&[("gone", 0x1)])(s);
            s.exports = vec![("base_api", 0x3)];
        });
        let top = module("vendor_boot", "top.ko", |s| {
            uses(&[("base_api", 0x3)])(s);
            s.modinfo[2] = "depends=base";
        });
        let set = set(vec![partition(
            "vendor_boot",
            vec![base, top],
            "top.ko\n",
            "top.ko: base.ko\nbase.ko:\n",
            &[],
        )]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        let top = result(&report, "vendor_boot/top.ko");
        assert_eq!(top.status, ModuleStatus::Fail);
        assert!(top.issues.contains(&Issue::DependencyFailed {
            deps: vec!["base.ko".into()]
        }));
        assert!(top.issues.iter().any(|issue| matches!(
            issue,
            Issue::ProviderNotLoaded { symbols } if symbols[0].symbol == "base_api" && symbols[0].module == "base"
        )));
        assert_eq!(report.symbol_view.modules_with_missing_symbols, 1);
        assert_eq!(report.symbol_view.missing_symbols[0].symbol, "gone");
        assert_eq!(report.symbol_view.modules_with_crc_mismatch, 0);
        assert_eq!(
            result(&report, "vendor_boot/base.ko").role,
            Role::Dependency
        );
        assert!(!report.passed);
    }

    #[test]
    fn soft_dependencies_load_first_and_same_named_copies_are_shadowed() {
        let early = module("vendor_boot", "early.ko", |s| {
            s.exports = vec![("early_api", 0x9)]
        });
        let late = module("vendor_boot", "late.ko", uses(&[("early_api", 0x9)]));
        let dup_a = module("vendor_boot", "dup.ko", |s| {
            s.exports = vec![("dup_api", 0x1)]
        });
        let dup_b = module("vendor_dlkm", "dup.ko", |s| {
            s.exports = vec![("dup_api", 0x1)]
        });
        let set = set(vec![
            partition(
                "vendor_boot",
                vec![early, late, dup_a],
                "late.ko\ndup.ko\n",
                "",
                &[("softdep", "softdep late pre: early\n")],
            ),
            partition("vendor_dlkm", vec![dup_b], "dup.ko\n", "", &[]),
        ]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        let early = result(&report, "vendor_boot/early.ko");
        let late = result(&report, "vendor_boot/late.ko");
        assert!(early.load_order < late.load_order);
        let shadow = result(&report, "vendor_dlkm/dup.ko");
        assert_eq!(shadow.shadowed_by.as_deref(), Some("vendor_boot/dup.ko"));
        assert_eq!(shadow.status, ModuleStatus::Pass);
        assert_eq!(report.partitions[1].shadowed, 1);
    }

    #[test]
    fn system_dlkm_modules_load_only_when_a_vendor_module_depends_on_them() {
        let wanted = module("system_dlkm", "wanted.ko", |s| {
            s.exports = vec![("wanted_api", 0x1)]
        });
        let nested = module("system_dlkm", "nested.ko", |s| {
            s.exports = vec![("nested_api", 0x2)];
            uses(&[("wanted_api", 0x1)])(s);
            s.modinfo[2] = "depends=wanted";
        });
        let unused = module("system_dlkm", "unused.ko", |s| {
            s.exports = vec![("unused_api", 0x3)]
        });
        let vendor = module("vendor_dlkm", "vendor.ko", |s| {
            uses(&[("nested_api", 0x2), ("wanted_api", 0x1)])(s);
            s.modinfo[2] = "depends=nested,wanted";
        });
        let set = set(vec![
            partition(
                "vendor_dlkm",
                vec![vendor],
                "vendor.ko\n",
                "/vendor/lib/modules/vendor.ko: /system/lib/modules/nested.ko /system/lib/modules/wanted.ko\n/system/lib/modules/nested.ko: /system/lib/modules/wanted.ko\n/system/lib/modules/wanted.ko:\n",
                &[],
            ),
            partition(
                "system_dlkm",
                vec![wanted, nested, unused],
                "kernel/wanted.ko\nkernel/nested.ko\nkernel/unused.ko\n",
                "kernel/wanted.ko:\nkernel/nested.ko: kernel/wanted.ko\nkernel/unused.ko:\n",
                &[],
            ),
        ]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert_eq!(report.system_dlkm_load, SystemDlkmLoad::Dependencies);
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        let wanted = result(&report, "system_dlkm/wanted.ko");
        let nested = result(&report, "system_dlkm/nested.ko");
        let vendor = result(&report, "vendor_dlkm/vendor.ko");
        assert_eq!(wanted.role, Role::Dependency);
        assert_eq!(nested.role, Role::Dependency);
        assert!(wanted.load_order < nested.load_order);
        assert!(nested.load_order < vendor.load_order);
        let unused = result(&report, "system_dlkm/unused.ko");
        assert_eq!(unused.role, Role::NotLoaded);
        assert!(unused.load_order.is_none());
        assert!(!unused.counts_as_failure());
        let summary = report
            .partitions
            .iter()
            .find(|p| p.partition == "system_dlkm")
            .unwrap();
        assert_eq!(
            (summary.not_loaded, summary.passed, summary.failed),
            (1, 2, 0)
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.starts_with("1 system_dlkm modules are not loaded"))
        );
    }

    #[test]
    fn a_not_loaded_module_that_would_clash_is_not_a_failure() {
        let gki = module("system_dlkm", "alloc.ko", |s| {
            s.exports = vec![("alloc_api", 0x36)]
        });
        let vendor = module("vendor_dlkm", "vendor_alloc.ko", |s| {
            s.exports = vec![("alloc_api", 0x36)]
        });
        let anchor = module("system_dlkm", "anchor.ko", |_| {});
        let set = set(vec![
            partition(
                "vendor_dlkm",
                vec![vendor],
                "vendor_alloc.ko\n",
                "vendor_alloc.ko: /system/lib/modules/anchor.ko\n",
                &[],
            ),
            partition(
                "system_dlkm",
                vec![gki, anchor],
                "alloc.ko\n",
                "alloc.ko:\nanchor.ko:\n",
                &[],
            ),
        ]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert!(report.passed);
        assert_eq!(report.failures().count(), 0);
        assert!(report.export_conflicts.is_empty());
        let gki = result(&report, "system_dlkm/alloc.ko");
        assert_eq!(gki.role, Role::NotLoaded);
        assert_eq!(
            gki.status,
            ModuleStatus::Fail,
            "checked apart, never loaded"
        );
        assert!(report.partitions[1].reasons.is_empty());
    }

    #[test]
    fn the_vendor_blocklist_filters_the_second_stage_list_only() {
        let blocked = module("vendor_dlkm", "blocked.ko", |s| {
            s.exports = vec![("blocked_api", 0x1)]
        });
        let needed = module("vendor_dlkm", "needed.ko", |s| {
            s.exports = vec![("needed_api", 0x2)]
        });
        let user = module("vendor_dlkm", "user.ko", |s| {
            uses(&[("needed_api", 0x2)])(s);
            s.modinfo[2] = "depends=needed";
        });
        let boot = module("vendor_boot", "boot_blocked.ko", |_| {});
        let set = set(vec![
            partition(
                "vendor_boot",
                vec![boot],
                "boot_blocked.ko\n",
                "",
                &[("blocklist", "blocklist boot-blocked\n")],
            ),
            partition(
                "vendor_dlkm",
                vec![blocked, needed, user],
                "blocked.ko\nneeded.ko\nuser.ko\n",
                "blocked.ko:\nneeded.ko:\nuser.ko: needed.ko /system/lib/modules/anchor.ko\n",
                &[("blocklist", "blocklist blocked\nblocklist needed\n")],
            ),
            partition(
                "system_dlkm",
                vec![module("system_dlkm", "anchor.ko", |_| {})],
                "",
                "anchor.ko:\n",
                &[],
            ),
        ]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        let blocked = result(&report, "vendor_dlkm/blocked.ko");
        assert_eq!(blocked.role, Role::Unlisted);
        assert!(blocked.load_order.is_none() && blocked.blocklisted);
        let needed = result(&report, "vendor_dlkm/needed.ko");
        assert_eq!(
            needed.role,
            Role::Dependency,
            "modprobe still loads a blocklisted module another module depends on"
        );
        assert!(needed.load_order < result(&report, "vendor_dlkm/user.ko").load_order);
        let boot = result(&report, "vendor_boot/boot_blocked.ko");
        assert_eq!(boot.role, Role::Listed, "the first stage is not filtered");
        assert!(report.notes.iter().any(|n| n.contains(
            "2 modules.load entries of vendor_dlkm are filtered out by modules.blocklist"
        ) && n.contains("vendor_dlkm/blocked.ko")));
    }

    #[test]
    fn symbols_of_a_not_loaded_system_dlkm_module_are_not_available() {
        let gki = module("system_dlkm", "gki.ko", |s| {
            s.exports = vec![("gki_api", 0x1)]
        });
        let vendor = module("vendor_dlkm", "vendor.ko", uses(&[("gki_api", 0x1)]));
        let anchor = module("system_dlkm", "anchor.ko", |_| {});
        let set = set(vec![
            partition(
                "vendor_dlkm",
                vec![vendor],
                "vendor.ko\n",
                "vendor.ko: /system/lib/modules/anchor.ko\n",
                &[],
            ),
            partition(
                "system_dlkm",
                vec![gki, anchor],
                "gki.ko\n",
                "gki.ko:\nanchor.ko:\n",
                &[],
            ),
        ]);
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert!(!report.passed);
        let vendor = result(&report, "vendor_dlkm/vendor.ko");
        assert!(vendor.issues.iter().any(|issue| matches!(
            issue,
            Issue::ProviderNotLoaded { symbols } if symbols[0].module == "gki"
        )));
        assert_eq!(report.symbol_view.modules_with_missing_symbols, 1);
    }

    fn list_mode_set(system_blocklist: &str) -> LoadedSet {
        let gki_alloc = module("system_dlkm", "alloc.ko", |s| {
            s.exports = vec![("alloc_api", 0x36)]
        });
        let gki_user = module("system_dlkm", "user.ko", uses(&[("alloc_api", 0x36)]));
        let gki_only = module("system_dlkm", "gki_only.ko", |s| {
            s.exports = vec![("gki_api", 0x5)]
        });
        let vendor_alloc = module("vendor_dlkm", "alloc.ko", |s| {
            s.exports = vec![("alloc_api", 0x18)]
        });
        let vendor_user = module(
            "vendor_dlkm",
            "user.ko",
            uses(&[("alloc_api", 0x18), ("gki_api", 0x5)]),
        );
        let test_only = module("vendor_dlkm", "test_only.ko", |_| {});
        set(vec![
            partition(
                "vendor_dlkm",
                vec![vendor_alloc, vendor_user, test_only],
                "user.ko\nalloc.ko\ntest_only.ko\n",
                "/vendor/lib/modules/user.ko: /vendor/lib/modules/alloc.ko\n/vendor/lib/modules/alloc.ko:\n",
                &[
                    ("blocklist", "blocklist test-only\n"),
                    ("system_blocklist", system_blocklist),
                ],
            ),
            partition(
                "system_dlkm",
                vec![gki_alloc, gki_user, gki_only],
                "kernel/mm/gki_only.ko\nkernel/mm/alloc.ko\nkernel/mm/user.ko\n",
                "kernel/mm/alloc.ko:\nkernel/mm/user.ko: kernel/mm/alloc.ko\nkernel/mm/gki_only.ko:\n",
                &[],
            ),
        ])
    }

    /// The modules the shared load model says load are the ones the
    /// simulation loads, on a set whose modules all pass.
    fn assert_model_matches(set: &LoadedSet) {
        let report = run(set, &reference(&[]), Options::default()).unwrap();
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        let simulated: BTreeSet<String> = report
            .modules
            .iter()
            .filter(|m| m.load_order.is_some() && !m.blocked && m.shadowed_by.is_none())
            .map(ModuleResult::key)
            .collect();
        let empty = reference(&[]);
        let sim = Sim::new(set, &empty);
        let modelled: BTreeSet<String> = sim
            .model
            .loads()
            .into_iter()
            .map(|slot| format!("{}/{}", set.partitions[slot.0].name, sim.model.file(slot)))
            .collect();
        assert_eq!(modelled, simulated);
    }

    #[test]
    fn the_shared_load_model_loads_what_the_simulation_loads() {
        assert_model_matches(&list_mode_set("blocklist alloc\nblocklist user\n"));
        assert_model_matches(&list_mode_set(""));
        let wanted = module("system_dlkm", "wanted.ko", |s| {
            s.exports = vec![("wanted_api", 0x1)]
        });
        let unused = module("system_dlkm", "unused.ko", |_| {});
        let early = module("vendor_boot", "early.ko", |_| {});
        let vendor = module("vendor_dlkm", "vendor.ko", |s| {
            uses(&[("wanted_api", 0x1)])(s);
            s.modinfo[2] = "depends=wanted";
        });
        let helper = module("vendor_dlkm", "helper.ko", |_| {});
        assert_model_matches(&set(vec![
            partition("vendor_boot", vec![early], "early.ko\n", "early.ko:\n", &[]),
            partition(
                "vendor_dlkm",
                vec![vendor, helper],
                "vendor.ko\n",
                "/vendor/lib/modules/vendor.ko: /system/lib/modules/wanted.ko\n",
                &[("softdep", "softdep vendor post: helper\n")],
            ),
            partition(
                "system_dlkm",
                vec![wanted, unused],
                "kernel/wanted.ko\nkernel/unused.ko\n",
                "kernel/wanted.ko:\nkernel/unused.ko:\n",
                &[],
            ),
        ]));
    }

    #[test]
    fn without_system_dependencies_in_the_vendor_modules_dep_system_dlkm_loads_by_list() {
        let set = list_mode_set("blocklist alloc\nblocklist user\n");
        let report = run(&set, &reference(&[]), Options::default()).unwrap();
        assert_eq!(report.system_dlkm_load, SystemDlkmLoad::List);
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        assert_eq!(report.failures().count(), 0);
        let gki_only = result(&report, "system_dlkm/gki_only.ko");
        assert_eq!(gki_only.role, Role::Listed);
        assert!(gki_only.load_order < result(&report, "vendor_dlkm/user.ko").load_order);
        for file in ["alloc.ko", "user.ko"] {
            let vendor = result(&report, &format!("vendor_dlkm/{file}"));
            assert_eq!(vendor.status, ModuleStatus::Pass);
            assert!(vendor.load_order.is_some() && vendor.shadowed_by.is_none());
            let gki = result(&report, &format!("system_dlkm/{file}"));
            assert_eq!(
                gki.role,
                Role::Unlisted,
                "filtered by system_dlkm.modules.blocklist"
            );
            assert_eq!(
                gki.shadowed_by.as_deref(),
                Some(format!("vendor_dlkm/{file}").as_str())
            );
            assert!(gki.load_order.is_none());
        }
        let test_only = result(&report, "vendor_dlkm/test_only.ko");
        assert!(test_only.role == Role::Unlisted && test_only.load_order.is_none());
        assert_eq!(report.symbol_view.modules_with_crc_mismatch, 0);
        assert!(report.notes.iter().any(|n| n.starts_with(
            "2 modules.load entries of system_dlkm are filtered out by vendor_dlkm's system_dlkm.modules.blocklist"
        )));
        assert!(report.notes.iter().any(|n| n.starts_with(
            "1 modules.load entries of vendor_dlkm are filtered out by modules.blocklist"
        )));
    }

    #[test]
    fn without_a_system_blocklist_entry_the_gki_copy_loads_and_shadows_the_vendor_copy() {
        let report = run(&list_mode_set(""), &reference(&[]), Options::default()).unwrap();
        assert!(report.passed, "{:?}", report.failures().collect::<Vec<_>>());
        for file in ["alloc.ko", "user.ko"] {
            let gki = result(&report, &format!("system_dlkm/{file}"));
            assert!(gki.role == Role::Listed && gki.status == ModuleStatus::Pass);
            let vendor = result(&report, &format!("vendor_dlkm/{file}"));
            assert_eq!(
                vendor.shadowed_by.as_deref(),
                Some(format!("system_dlkm/{file}").as_str())
            );
            assert!(vendor.load_order.is_none());
        }
    }

    fn conflict_set(first_stage: bool) -> LoadedSet {
        let make = |partition: &str, file: &str| {
            module(partition, file, |s| s.exports = vec![("shared", 0x1)])
        };
        let plain = |file: &str| module("vendor_dlkm", file, |_| {});
        if first_stage {
            set(vec![
                partition(
                    "vendor_boot",
                    vec![make("vendor_boot", "early.ko")],
                    "early.ko\n",
                    "",
                    &[],
                ),
                partition(
                    "vendor_dlkm",
                    vec![make("vendor_dlkm", "late.ko")],
                    "late.ko\n",
                    "",
                    &[],
                ),
            ])
        } else {
            set(vec![partition(
                "vendor_dlkm",
                vec![
                    plain("head.ko"),
                    make("vendor_dlkm", "a.ko"),
                    make("vendor_dlkm", "b.ko"),
                ],
                "head.ko\na.ko\nb.ko\n",
                "",
                &[],
            )])
        }
    }

    #[test]
    fn symbols_exported_by_two_loaded_modules_are_a_conflict() {
        let report = run(&conflict_set(false), &reference(&[]), Options::default()).unwrap();
        assert!(!report.passed);
        assert_eq!(
            report.export_conflicts,
            [ExportConflict {
                symbol: "shared".into(),
                modules: vec!["vendor_dlkm/a.ko".into(), "vendor_dlkm/b.ko".into()],
                order_dependent: true,
            }]
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.starts_with("1 symbols are exported by two modules that both load"))
        );
    }

    #[test]
    fn a_conflict_with_a_first_stage_module_is_not_order_dependent() {
        let report = run(&conflict_set(true), &reference(&[]), Options::default()).unwrap();
        assert_eq!(
            report.export_conflicts,
            [ExportConflict {
                symbol: "shared".into(),
                modules: vec!["vendor_boot/early.ko".into(), "vendor_dlkm/late.ko".into()],
                order_dependent: false,
            }]
        );
        assert_eq!(
            result(&report, "vendor_dlkm/late.ko").status,
            ModuleStatus::Fail
        );
    }

    #[test]
    fn the_first_second_stage_module_loads_before_the_parallel_rest() {
        let report = run(&conflict_set(false), &reference(&[]), Options::default()).unwrap();
        let head = result(&report, "vendor_dlkm/head.ko");
        assert_eq!(head.load_order, Some(0));
        assert_eq!(
            result(&report, "vendor_dlkm/a.ko").status,
            ModuleStatus::Pass
        );
    }

    #[test]
    fn flavor_and_kmi_must_match_unless_ignored() {
        let one = module("vendor_boot", "a.ko", |_| {});
        let set = set(vec![partition("vendor_boot", vec![one], "a.ko\n", "", &[])]);
        let mut other = reference(&[]);
        other.kmi = Some(RefKmi {
            branch: "android14-6.1".into(),
            generation: Some(12),
        });
        let err = run(&set, &other, Options::default()).unwrap_err();
        assert!(err.is::<ConfigError>());
        assert!(err.to_string().contains("kmi generation differs"), "{err}");
        let ok = run(&set, &other, Options { ignore_kmi: true }).unwrap();
        assert!(ok.matches.iter().any(|m| m.status == "mismatch (ignored)"));

        let mut ogki = reference(&[]);
        ogki.flavor = Some(Flavor::Ogki);
        assert!(
            run(&set, &ogki, Options::default())
                .unwrap_err()
                .to_string()
                .contains("flavor differs")
        );

        let mut unknown = reference(&[]);
        unknown.kmi = None;
        unknown.flavor = None;
        let report = run(&set, &unknown, Options::default()).unwrap();
        assert!(report.matches.iter().all(|m| m.status == "skipped"));
    }

    #[test]
    fn vermagic_is_read_from_the_image() {
        let release = "6.1.138-android14-11-lunar-1";
        let mut image = vec![0u8; 16];
        image.extend(format!("Linux version {release} (b@h) #1\n").bytes());
        image.push(0);
        image.extend(format!("{release} {MAGIC}").bytes());
        image.extend([0u8; 8]);
        assert_eq!(
            kernel_vermagic(&image, release),
            Some(format!("{release} {MAGIC}"))
        );
        assert_eq!(kernel_vermagic(b"nothing", release), None);
    }

    #[test]
    fn symvers_entries_of_modules_are_not_kernel_exports() {
        let (exports, ignored) = kernel_exports(
            "0x1\ta\tvmlinux\tEXPORT_SYMBOL\t\n0x2\tb\tdrivers/x/mod\tEXPORT_SYMBOL_GPL\t\n",
        );
        assert_eq!(exports.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(ignored, 1);
        assert_eq!(
            RefKmi::parse("android14-6.1:11").unwrap().generation,
            Some(11)
        );
        assert!(RefKmi::parse("android14-6.1").is_err());
        assert_eq!(
            parse_stg_spec("android14-6.1@tag").unwrap(),
            ("android14-6.1", "tag")
        );
        assert!(parse_stg_spec("nope").is_err());
    }

    fn scratch(name: &str) -> Home {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/verify")
            .join(name);
        let _ = crate::infra::home::remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        Home::new(dir)
    }

    #[test]
    fn a_profile_name_selects_its_newest_build() {
        let home = scratch("profile");
        for (id, profile, built) in [
            ("p-1-a", "p", "2026-10-01T00:00:00Z"),
            ("p-1-b", "p", "2026-10-03T00:00:00Z"),
            ("q-1-a", "q", "2026-10-05T00:00:00Z"),
        ] {
            home.write(
                format!("dist/{id}/build.json"),
                format!("{{\"profile\":\"{profile}\",\"built_at\":\"{built}\"}}"),
            )
            .unwrap();
        }
        assert_eq!(resolve_build(&home, "p").unwrap().0, "p-1-b");
        assert_eq!(resolve_build(&home, "q-1-a").unwrap().0, "q-1-a");
        let err = resolve_build(&home, "zzz").unwrap_err();
        assert!(err.is::<ConfigError>());
    }

    #[test]
    fn the_stg_is_downloaded_once_and_cached_with_its_checksum() {
        let home = scratch("stg");
        let project = Project::load(&Project::discover(&fixture_project()).unwrap()).unwrap();
        let source = project.source("android14-6.1").unwrap();
        let Repo::Git { url, .. } = &source.repo else {
            panic!()
        };
        let file = home.root().join("served.stg");
        fs::write(
            &file,
            "elf_symbol {\n  id: 0x1\n  name: \"printk\"\n  crc: 0x11\n}\n",
        )
        .unwrap();
        let tag = "android14-6.1-2025-06_r17";
        let fetcher = FixtureFetcher::new().file(
            url.clone(),
            Some(GitRef::Tag(tag.to_string())),
            "android/abi_gki_aarch64.stg",
            &file,
        );
        let first = fetch_stg(&home, &fetcher, source, tag).unwrap();
        assert!(!first.cached);
        assert_eq!(first.sha256.len(), 64);
        let second = fetch_stg(&home, &FixtureFetcher::new(), source, tag).unwrap();
        assert!(second.cached);
        assert_eq!(second.sha256, first.sha256);
        fs::write(&first.path, "tampered").unwrap();
        assert!(fetch_stg(&home, &FixtureFetcher::new(), source, tag).is_err());
        let reference =
            load_stg(&project, &home, &fetcher, &format!("android14-6.1@{tag}")).unwrap();
        assert!(!reference.complete);
        assert_eq!(reference.exports["printk"].crc, "0x00000011");
        assert_eq!(reference.kmi.unwrap().label(), "android14-6.1:11");
        let err = fetch_stg(&home, &fetcher, source, "other-tag").unwrap_err();
        assert!(err.is::<ConfigError>());
    }

    #[test]
    fn the_stg_path_comes_from_the_source_configuration() {
        let home = scratch("stg-path");
        let project = Project::load(&Project::discover(&fixture_project()).unwrap()).unwrap();
        let source = project.source("android16-6.12").unwrap();
        let Repo::Git { url, .. } = &source.repo else {
            panic!()
        };
        let file = home.root().join("served.stg");
        fs::write(
            &file,
            "elf_symbol {\n  id: 0x1\n  name: \"printk\"\n  crc: 0x11\n}\n",
        )
        .unwrap();
        let tag = "android16-6.12-2026-03_r73";
        let fetcher = FixtureFetcher::new().file(
            url.clone(),
            Some(GitRef::Tag(tag.to_string())),
            "gki/aarch64/abi.stg",
            &file,
        );
        let stg = fetch_stg(&home, &fetcher, source, tag).unwrap();
        assert!(!stg.cached);
        let reference =
            load_stg(&project, &home, &fetcher, &format!("android16-6.12@{tag}")).unwrap();
        assert_eq!(reference.exports["printk"].crc, "0x00000011");
        assert_eq!(reference.kmi.unwrap().label(), "android16-6.12:6");
        let old = project.source("android14-6.1").unwrap();
        assert!(fetch_stg(&home, &fetcher, old, "android14-6.1-2025-06_r17").is_err());
    }

    fn blocked_set() -> LoadedSet {
        let blocked = module("vendor_boot", "my-blk.ko", |s| {
            uses(&[("gone", 0x1)])(s);
            s.exports = vec![("kernel_has_it", 0x5), ("only_blk_api", 0x6)];
        });
        let user = module("vendor_boot", "user.ko", |s| {
            uses(&[("kernel_has_it", 0x5)])(s);
            s.modinfo[2] = "depends=my_blk";
        });
        set(vec![partition(
            "vendor_boot",
            vec![blocked, user],
            "my-blk.ko\nuser.ko\n",
            "my-blk.ko:\nuser.ko: my-blk.ko\n",
            &[],
        )])
    }

    #[test]
    fn blocked_modules_are_neither_loaded_nor_checked() {
        let mut reference = reference(&[("kernel_has_it", "0x5")]);
        reference.add_kernel_blocklist(&["my-blk"], "cli");
        let report = run(&blocked_set(), &reference, Options::default()).unwrap();
        let blk = result(&report, "vendor_boot/my-blk.ko");
        assert_eq!(blk.status, ModuleStatus::Blocked);
        assert!(blk.blocked && blk.issues.is_empty());
        assert_eq!(blk.role, Role::Listed);
        let user = result(&report, "vendor_boot/user.ko");
        assert_eq!(user.status, ModuleStatus::Pass, "{:?}", user.issues);
        assert!(!user.blocked);
        assert!(report.passed && report.exit_code == 0);
        assert_eq!(report.partitions[0].blocked, 1);
        assert_eq!(report.partitions[0].passed, 1);
        assert_eq!(report.partitions[0].failed, 0);
        assert_eq!(report.reference.kernel_blocklist, ["my_blk"]);
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("kernel blocklist (1 names): 1 modules are blocked"))
        );
        assert_eq!(report.symbol_view.modules_with_missing_symbols, 0);
    }

    #[test]
    fn without_the_blocklist_the_same_module_fails() {
        let report = run(
            &blocked_set(),
            &reference(&[("kernel_has_it", "0x5")]),
            Options::default(),
        )
        .unwrap();
        let blk = result(&report, "vendor_boot/my-blk.ko");
        assert_eq!(blk.status, ModuleStatus::Fail);
        assert!(!blk.blocked);
        assert!(!report.passed);
    }

    #[test]
    fn symbols_only_a_blocked_module_exports_are_missing() {
        let blocked = module("vendor_boot", "blk.ko", |s| {
            s.exports = vec![("only_blk_api", 0x6)];
        });
        let user = module("vendor_boot", "user.ko", uses(&[("only_blk_api", 0x6)]));
        let set = set(vec![partition(
            "vendor_boot",
            vec![blocked, user],
            "blk.ko\nuser.ko\n",
            "",
            &[],
        )]);
        let mut reference = reference(&[]);
        reference.add_kernel_blocklist(&["blk"], "cli");
        let report = run(&set, &reference, Options::default()).unwrap();
        let user = result(&report, "vendor_boot/user.ko");
        assert_eq!(user.status, ModuleStatus::Fail);
        assert_eq!(
            user.issues,
            [Issue::ProviderBlocked {
                symbols: vec![ProviderSymbol {
                    symbol: "only_blk_api".into(),
                    module: "blk".into()
                }]
            }]
        );
        assert!(!report.passed && report.exit_code == EXIT_VERIFY);
        assert_eq!(report.symbol_view.modules_with_missing_symbols, 1);
        assert_eq!(report.symbol_view.missing_symbols[0].symbol, "only_blk_api");

        reference.kind = "stg";
        reference.complete = false;
        let report = run(&set, &reference, Options::default()).unwrap();
        let user = result(&report, "vendor_boot/user.ko");
        assert_eq!(user.status, ModuleStatus::Pass);
        assert_eq!(user.undetermined, ["only_blk_api"]);
    }

    #[test]
    fn unlisted_modules_do_not_get_symbols_from_blocked_ones() {
        let blocked = module("vendor_boot", "blk.ko", |s| {
            s.exports = vec![("only_blk_api", 0x6)];
        });
        let loner = module("vendor_boot", "loner.ko", |s| {
            uses(&[("only_blk_api", 0x6)])(s);
            s.modinfo[2] = "depends=blk";
        });
        let unlisted_blocked = module("vendor_boot", "other.ko", |_| {});
        let set = set(vec![partition(
            "vendor_boot",
            vec![blocked, loner, unlisted_blocked],
            "",
            "loner.ko: blk.ko\nblk.ko:\nother.ko:\n",
            &[],
        )]);
        let mut reference = reference(&[]);
        reference.add_kernel_blocklist(&["blk", "other", "nothing"], "cli");
        let report = run(&set, &reference, Options::default()).unwrap();
        assert_eq!(
            result(&report, "vendor_boot/blk.ko").status,
            ModuleStatus::Blocked
        );
        assert_eq!(result(&report, "vendor_boot/other.ko").role, Role::Unlisted);
        assert_eq!(
            result(&report, "vendor_boot/other.ko").status,
            ModuleStatus::Blocked
        );
        let loner = result(&report, "vendor_boot/loner.ko");
        assert_eq!(loner.role, Role::Unlisted);
        assert!(matches!(loner.issues[0], Issue::ProviderBlocked { .. }));
        assert!(report.passed, "unlisted modules never set the exit code");
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("match no module of the set: nothing"))
        );
    }

    #[test]
    fn blocklist_sources_are_merged_and_reported() {
        let mut reference = reference(&[("kernel_has_it", "0x5")]);
        reference.add_kernel_blocklist(&["my-blk"], "list:qcom-debug");
        reference.add_kernel_blocklist(&["my_blk", "other"], "cli");
        reference.add_kernel_blocklist(&["my_blk"], "cli");
        assert_eq!(
            reference.kernel_blocklist_sources["my_blk"],
            ["cli", "list:qcom-debug"]
        );
        assert_eq!(reference.kernel_blocklist_sources["other"], ["cli"]);
        let report = run(&blocked_set(), &reference, Options::default()).unwrap();
        assert_eq!(report.reference.kernel_blocklist, ["my_blk", "other"]);
        assert_eq!(
            report.reference.kernel_blocklist_sources["my_blk"],
            ["cli", "list:qcom-debug"]
        );
        let document = serde_json::to_value(&report).unwrap();
        assert_eq!(
            document["reference"]["kernel_blocklist_sources"]["other"][0],
            "cli"
        );
    }

    #[test]
    fn blocklist_names_are_normalised() {
        let mut reference = reference(&[]);
        reference.add_kernel_blocklist(&["a-b", " c.ko ", "d/e.ko", "", "F_g"], "cli");
        assert_eq!(
            reference
                .kernel_blocklist
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            ["F_g", "a_b", "c", "e"]
        );
    }
}
