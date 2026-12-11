// SPDX-License-Identifier: Apache-2.0
pub mod ak3;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::build::{BUILD_FILE, dist_relative};
use crate::config::{Ak3Image, Flavor, Project, is_identifier};
use crate::infra::error::{ConfigError, ErrorDetails, ResultExt};
use crate::infra::home::Home;
use crate::infra::utc::UtcTime;
use crate::package::ak3::Installed;
use crate::plugin::keys::UnsafeKey;
use crate::source::content;

pub const IMAGE_FILE: &str = "Image";
pub const SCRIPT_FILE: &str = "anykernel.sh";
pub const COMPRESSION_LEVEL: i64 = 9;

const PROPERTIES: &str = "do.devicecheck=0
do.modules=0
do.systemless=0
do.cleanup=1
do.cleanuponabort=0
device.name1=
device.name2=
device.name3=
device.name4=
device.name5=
supported.versions=
supported.patchlevels=
supported.vendorpatchlevels=";

#[derive(Debug, Clone, Deserialize)]
pub struct InfoFeature {
    pub name: String,
    pub mode: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InfoToolchain {
    pub component: String,
    pub version: String,
}

/// `toolchain` of `build.json`: where the compilers came from.
#[derive(Debug, Clone, Deserialize)]
pub struct InfoOrigin {
    pub origin: String,
    #[serde(default)]
    pub tools: Vec<InfoSystemTool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InfoSystemTool {
    pub name: String,
    pub version: String,
}

/// One row of `vendors`: a repository whose features the build used.
#[derive(Debug, Clone, Deserialize)]
pub struct InfoVendor {
    pub id: String,
    pub commit: Option<String>,
    pub dirty: bool,
    pub head: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BuildInfo {
    pub build_id: String,
    pub kind: String,
    pub profile: Option<String>,
    pub version: Option<String>,
    #[serde(default)]
    pub package_version: Option<String>,
    pub source: String,
    pub tag: String,
    pub commit: String,
    pub kernel_release: String,
    pub image_sha256: String,
    pub source_date_epoch: i64,
    #[serde(default)]
    pub features: Vec<InfoFeature>,
    #[serde(default, rename = "unsafe")]
    pub unsafe_options: Vec<String>,
    /// The union of the effects of the unsafe keys.
    #[serde(default)]
    pub unsafe_effects: Vec<String>,
    /// Each unsafe key of `unsafe` with its suffix and installer banner.
    #[serde(default)]
    pub unsafe_keys: Vec<UnsafeKey>,
    #[serde(default)]
    pub toolchains: Vec<InfoToolchain>,
    /// Absent in builds made before it was recorded (the pinned prebuilts).
    #[serde(default)]
    pub toolchain: Option<InfoOrigin>,
    /// One row for each repository whose features the build used.
    #[serde(default)]
    pub vendors: Vec<InfoVendor>,
    pub repo_sha: Option<String>,
    pub repo_dirty: Option<bool>,
}

impl BuildInfo {
    /// The row of the lunar repository, which names the package's vendor.
    pub fn vendor(&self) -> Option<&InfoVendor> {
        self.vendors.iter().find(|v| v.id == "lunar")
    }

    /// The package's `vendor`: `none` without the row of the lunar
    /// repository, its locked commit, or `dirty` when a repository came
    /// from a working tree, lunar's first, then the others in the order of
    /// `vendors` (`of <id>` names another repository than lunar's).
    pub fn vendor_line(&self) -> String {
        let Some(lunar) = self.vendor() else {
            return "none".to_string();
        };
        let others = self.vendors.iter().filter(|v| v.id != "lunar");
        let tree = std::iter::once(lunar)
            .chain(others)
            .find(|v| v.commit.is_none());
        let Some(tree) = tree else {
            return lunar.commit.clone().unwrap_or_default();
        };
        let of = if tree.id == "lunar" {
            String::new()
        } else {
            format!(" of {}", tree.id)
        };
        match &tree.head {
            Some(head) => format!("dirty (working tree{of} on {head})"),
            None => format!("dirty (working tree{of})"),
        }
    }

    pub fn read(dist: &Path) -> Result<Self> {
        let path = dist.join(BUILD_FILE);
        let text = fs::read_to_string(&path)
            .with_context(|| {
                format!(
                    "cannot read {}; is it a finished build in {}?",
                    path.display(),
                    dist.parent().unwrap_or(dist).display()
                )
            })
            .coded(
                ErrorDetails::new("build.not_found")
                    .hint("pass the id of a finished build with a readable build.json")
                    .next("lunar build --help"),
            )?;
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSpec {
    pub kernel_string: String,
    pub line: Flavor,
    pub prefix: String,
    pub version: String,
    pub source_id: String,
    pub profile: String,
    pub tag: String,
    pub commit: String,
    pub kernel_release: String,
    pub install_warning: Option<String>,
    /// The unsafe keys of the build, in the order of their names.
    pub unsafe_keys: Vec<UnsafeKey>,
    pub features: Vec<(String, String)>,
    pub clang: String,
    pub vendor: String,
    pub ak3_commit: String,
    pub lunar_commit: String,
    pub epoch: i64,
}

impl PackageSpec {
    pub fn from_info(
        project: &Project,
        info: &BuildInfo,
        ak3_commit: &str,
    ) -> Result<(Self, Ak3Image)> {
        let profile_name = info
            .profile
            .as_deref()
            .filter(|_| info.kind == "profile")
            .with_context(|| format!("{} is not a profile build", info.build_id))?;
        // A channel build records its product version separately; older
        // builds have only `version`.
        let version = info
            .package_version
            .clone()
            .or_else(|| info.version.clone())
            .with_context(|| format!("{} has no version", info.build_id))?;
        let problems = crate::plugin::keys::record_problems(
            &info.unsafe_options,
            &info.unsafe_effects,
            &info.unsafe_keys,
        );
        if !problems.is_empty() {
            return Err(ConfigError::many(problems)
                .with_hint("package a build that this lunar made, or build the profile again")
                .into());
        }
        let profile = project.profile(profile_name)?;
        let ak3 = profile.ak3().ok_or_else(|| {
            ConfigError::new(format!(
                "profile {profile_name} has no [package.ak3] section"
            ))
        })?;
        let source = project.source(&info.source)?;
        let line = profile.effective_flavor(source);
        let release = project.config.release.line(line);
        let vendor = info.vendor_line();
        let lunar_commit = match (&info.repo_sha, info.repo_dirty) {
            (Some(sha), Some(true)) => format!("{sha}-dirty"),
            (Some(sha), _) => sha.clone(),
            (None, _) => "unknown".to_string(),
        };
        let system_clang = info
            .toolchain
            .as_ref()
            .filter(|t| t.origin == "system")
            .map(|t| {
                let version = t
                    .tools
                    .iter()
                    .find(|tool| tool.name == "clang")
                    .and_then(|tool| crate::source::system_toolchain::clang_version(&tool.version))
                    .unwrap_or("unknown");
                format!("system {version}")
            });
        let clang = system_clang.unwrap_or_else(|| {
            info.toolchains
                .iter()
                .find(|t| t.component == "clang")
                .map_or_else(|| "unknown".to_string(), |t| t.version.clone())
        });
        Ok((
            Self {
                kernel_string: ak3.kernel_string.clone(),
                line,
                prefix: release.package_prefix.clone(),
                version,
                source_id: info.source.clone(),
                profile: profile_name.to_string(),
                tag: info.tag.clone(),
                commit: info.commit.clone(),
                kernel_release: info.kernel_release.clone(),
                install_warning: (line == Flavor::Ogki)
                    .then(|| release.install_warning.clone())
                    .flatten(),
                unsafe_keys: info.unsafe_keys.clone(),
                features: info
                    .features
                    .iter()
                    .map(|f| (f.name.clone(), f.mode.clone()))
                    .collect(),
                clang,
                vendor,
                ak3_commit: ak3_commit.to_string(),
                lunar_commit,
                epoch: info.source_date_epoch,
            },
            ak3.image,
        ))
    }

    pub fn line_label(&self) -> String {
        self.line.as_str().to_ascii_uppercase()
    }
}

pub fn check_image(image: Ak3Image) -> Result<(), ConfigError> {
    match image {
        Ak3Image::Image => Ok(()),
        other => Err(ConfigError::new(format!(
            "package.ak3.image = \"{}\" is not supported yet (only \"Image\")",
            other.file_name()
        ))),
    }
}

pub fn package_name(spec: &PackageSpec) -> Result<String, ConfigError> {
    let mut problems = Vec::new();
    for (what, value) in [
        ("package_prefix", &spec.prefix),
        ("version", &spec.version),
        ("source id", &spec.source_id),
    ] {
        if !is_identifier(value) {
            problems.push(format!(
                "{what} {value:?} cannot be used in a package file name"
            ));
        }
    }
    if !problems.is_empty() {
        return Err(ConfigError::many(problems));
    }
    let mut name = format!("{}-{}-{}", spec.prefix, spec.version, spec.source_id);
    // As in `uname -r`: the suffix of each unsafe key, by key name.
    let mut keys: Vec<&UnsafeKey> = spec.unsafe_keys.iter().collect();
    keys.sort_by(|a, b| a.key.cmp(&b.key));
    for key in keys {
        name.push('-');
        name.push_str(&key.suffix);
    }
    name.push_str(".zip");
    Ok(name)
}

pub fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn banner_lines(spec: &PackageSpec) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(warning) = &spec.install_warning {
        lines.push(single_line(warning));
        lines.push(" ".to_string());
    }
    lines.push(format!(
        "{} {} {}",
        spec.kernel_string,
        spec.line_label(),
        spec.version
    ));
    lines.push(format!("Source: {}", spec.source_id));
    lines.push(format!("Kernel release: {}", spec.kernel_release));
    // lunar's line first, then the lines of the plugin that registers the
    // key (checked when the build recorded them, and again on reading).
    for key in &spec.unsafe_keys {
        lines.push(" ".to_string());
        lines.push(format!("WARNING: unsafe option {} is enabled.", key.key));
        lines.extend(key.banner.iter().cloned());
    }
    lines
}

pub fn render_script(spec: &PackageSpec) -> Result<String, ConfigError> {
    if !spec
        .kernel_string
        .chars()
        .all(|c| (c.is_ascii_graphic() || c == ' ') && c != '\'')
    {
        return Err(ConfigError::new(
            "package.ak3.kernel_string must be printable ASCII without single quotes",
        ));
    }
    let mut banner = String::new();
    for line in banner_lines(spec) {
        banner.push_str(&format!("ui_print {};\n", sh_quote(&line)));
    }
    Ok(format!(
        "### AnyKernel3 Ramdisk Mod Script
## osm0sis @ xda-developers
## @generated by lunar for {profile}. Do not edit; run \"lunar package <build-id>\" to regenerate.

### AnyKernel setup
# global properties
properties() {{ '
kernel.string={kernel_string} {version}
{PROPERTIES}
'; }} # end properties


### AnyKernel install
# boot shell variables
BLOCK=boot;
IS_SLOT_DEVICE=auto;
RAMDISK_COMPRESSION=auto;
PATCH_VBMETA_FLAG=auto;

# import functions/variables and setup patching - see for reference (DO NOT REMOVE)
. tools/ak3-core.sh;

{banner}
# boot install
split_boot; # skip ramdisk unpack, only the kernel is replaced

flash_boot; # skip ramdisk repack
## end boot install
",
        profile = spec.profile,
        kernel_string = spec.kernel_string,
        version = spec.version,
    ))
}

pub fn render_comment(spec: &PackageSpec) -> String {
    let features = if spec.features.is_empty() {
        "none".to_string()
    } else {
        spec.features
            .iter()
            .map(|(name, mode)| format!("{name} ({mode})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unsafe_options = if spec.unsafe_keys.is_empty() {
        "none".to_string()
    } else {
        spec.unsafe_keys
            .iter()
            .map(|k| k.key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let text = format!(
        "{} {} {}\nline: {}\nversion: {}\nsource: {}\nprofile: {}\ntag: {} ({})\nkernel release: {}\nfeatures: {}\nunsafe: {}\ntoolchain: clang {}\nvendor: {}\nak3: {}\nlunar: {}\n",
        spec.kernel_string,
        spec.line_label(),
        spec.version,
        spec.line,
        spec.version,
        spec.source_id,
        spec.profile,
        spec.tag,
        spec.commit,
        spec.kernel_release,
        features,
        unsafe_options,
        spec.clang,
        spec.vendor,
        spec.ak3_commit,
        spec.lunar_commit,
    );
    text.chars()
        .map(|c| {
            if c == '\n' || c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub executable: bool,
    pub source: EntrySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySource {
    File(PathBuf),
    Bytes(Vec<u8>),
}

pub fn excluded(relative: &str) -> bool {
    if relative.split('/').any(|part| part.starts_with(".git")) {
        return true;
    }
    let name = relative.rsplit('/').next().unwrap_or(relative);
    if name == "placeholder" {
        return true;
    }
    if !relative.contains('/') {
        return relative == SCRIPT_FILE
            || relative == "README.md"
            || name.starts_with("Image")
            || name.starts_with("zImage");
    }
    false
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<Entry>) -> Result<()> {
    let mut children: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("cannot read {}", dir.display()))?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let path = child.path();
        let relative = path
            .strip_prefix(root)
            .expect("walked path is below the root")
            .to_string_lossy()
            .into_owned();
        if relative.split('/').any(|part| part.starts_with(".git")) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("cannot stat {}", path.display()))?;
        if metadata.is_dir() {
            walk(root, &path, out)?;
        } else if metadata.is_file() {
            if !excluded(&relative) {
                out.push(Entry {
                    path: relative,
                    executable: metadata.permissions().mode() & 0o111 != 0,
                    source: EntrySource::File(path),
                });
            }
        } else {
            bail!("unsupported file type in AnyKernel3 at {}", path.display());
        }
    }
    Ok(())
}

pub fn collect_entries(ak3_dir: &Path, image: &Path, script: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    walk(ak3_dir, ak3_dir, &mut entries)?;
    if !entries.iter().any(|e| e.path == "LICENSE") {
        bail!(
            "AnyKernel3 at {} has no LICENSE file; it must stay in every package",
            ak3_dir.display()
        );
    }
    if !entries.iter().any(|e| e.path == "tools/ak3-core.sh") {
        bail!(
            "AnyKernel3 at {} has no tools/ak3-core.sh",
            ak3_dir.display()
        );
    }
    entries.push(Entry {
        path: SCRIPT_FILE.to_string(),
        executable: true,
        source: EntrySource::Bytes(script.as_bytes().to_vec()),
    });
    entries.push(Entry {
        path: IMAGE_FILE.to_string(),
        executable: false,
        source: EntrySource::File(image.to_path_buf()),
    });
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(entries)
}

pub fn zip_time(epoch: i64) -> Result<DateTime> {
    let clamped = epoch.max(315_532_800);
    let time = UtcTime::from_epoch(clamped);
    let date = time.date();
    let seconds = clamped.rem_euclid(86_400);
    DateTime::from_date_and_time(
        date.year,
        date.month,
        date.day,
        u8::try_from(seconds / 3600)?,
        u8::try_from(seconds % 3600 / 60)?,
        u8::try_from(seconds % 60)?,
    )
    .map_err(|_| anyhow::anyhow!("source date {epoch} cannot be stored in a zip file"))
}

pub fn write_zip<W: Write + std::io::Seek>(
    out: W,
    entries: &[Entry],
    epoch: i64,
    comment: &str,
) -> Result<W> {
    let time = zip_time(epoch)?;
    let mut zip = ZipWriter::new(out);
    for entry in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(COMPRESSION_LEVEL))
            .last_modified_time(time)
            .unix_permissions(if entry.executable { 0o755 } else { 0o644 })
            .large_file(false);
        zip.start_file(entry.path.as_str(), options)
            .with_context(|| format!("cannot add {} to the zip", entry.path))?;
        match &entry.source {
            EntrySource::Bytes(bytes) => zip.write_all(bytes)?,
            EntrySource::File(path) => {
                let mut file = fs::File::open(path)
                    .with_context(|| format!("cannot open {}", path.display()))?;
                std::io::copy(&mut file, &mut zip)
                    .with_context(|| format!("cannot read {}", path.display()))?;
            }
        }
    }
    zip.set_comment(comment)
        .context("cannot set the zip comment")?;
    zip.finish().context("cannot finish the zip")
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PackageRecord {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub ak3_commit: String,
    pub unchanged: bool,
}

pub fn package(
    project: &Project,
    home: &Home,
    build_id: &str,
    ak3: &Installed,
    force: bool,
) -> Result<PackageRecord> {
    let dist = home.join(dist_relative(build_id))?;
    let info = BuildInfo::read(&dist)?;
    let (spec, image) = PackageSpec::from_info(project, &info, &ak3.locked.commit)?;
    let build: serde_json::Value = serde_json::from_slice(&fs::read(dist.join(BUILD_FILE))?)?;
    crate::plugin::scan_record::check(project, home, &build)?;
    check_image(image)?;
    let image_path = dist.join(image.file_name());
    let image_hash = content::sha256_file(&image_path)
        .with_context(|| format!("{} is missing from the build", image.file_name()))?;
    if image_hash != info.image_sha256 {
        bail!(
            "{} has sha256 {image_hash} but build.json recorded {}",
            image_path.display(),
            info.image_sha256
        );
    }
    let script = render_script(&spec)?;
    let name = package_name(&spec)?;
    let entries = collect_entries(&ak3.dir, &image_path, &script)?;
    let target = dist.join(&name);
    let staging = dist.join(format!(".{name}.tmp"));
    let file = fs::File::create(&staging)
        .with_context(|| format!("cannot create {}", staging.display()))?;
    let written = write_zip(file, &entries, spec.epoch, &render_comment(&spec))
        .and_then(|file| file.sync_all().context("cannot flush the zip"));
    if let Err(err) = written {
        let _ = fs::remove_file(&staging);
        return Err(err);
    }
    let sha256 = content::sha256_file(&staging)?;
    let size = fs::metadata(&staging)?.len();
    let unchanged = match content::sha256_file(&target) {
        Ok(existing) if existing == sha256 => true,
        Ok(_) if !force => {
            let _ = fs::remove_file(&staging);
            bail!(
                "{} already exists with different content (use --force to replace it)",
                target.display()
            );
        }
        _ => false,
    };
    if unchanged {
        fs::remove_file(&staging)?;
    } else {
        fs::rename(&staging, &target)
            .with_context(|| format!("cannot move the package to {}", target.display()))?;
    }
    let record = PackageRecord {
        name,
        path: target.display().to_string(),
        sha256,
        size,
        ak3_commit: ak3.locked.commit.clone(),
        unchanged,
    };
    write_record(&dist, &record)?;
    Ok(record)
}

pub fn write_record(dist: &Path, record: &PackageRecord) -> Result<()> {
    let path = dist.join(BUILD_FILE);
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let mut package = serde_json::to_value(record)?;
    if let Some(fields) = package.as_object_mut() {
        fields.remove("unchanged");
    }
    value["package"] = package;
    fs::write(&path, serde_json::to_string_pretty(&value)?)
        .with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::time::{Duration, SystemTime};

    use zip::ZipArchive;

    use super::*;

    const AK3_COMMIT: &str = "020dfeccf9d7e962a48400fc94d3e451df92eead";
    const SOURCE_COMMIT: &str = "b736d0489dcde491f3fb9e8a1ab814845924f1f7";
    const EPOCH: i64 = 1_749_717_677;

    fn spec() -> PackageSpec {
        PackageSpec {
            kernel_string: "LunarKernel".to_string(),
            line: Flavor::Gki,
            prefix: "LunarKernel-GKI".to_string(),
            version: "2026.10.1".to_string(),
            source_id: "android14-6.1".to_string(),
            profile: "gki-android14-6.1".to_string(),
            tag: "android14-6.1-2025-06_r17".to_string(),
            commit: SOURCE_COMMIT.to_string(),
            kernel_release: "6.1.138-android14-11-lunar-2026.10.1".to_string(),
            install_warning: None,
            unsafe_keys: Vec::new(),
            features: vec![
                ("lunar_hooks".to_string(), "builtin".to_string()),
                ("lunar_info".to_string(), "module".to_string()),
            ],
            clang: "r487747c".to_string(),
            vendor: "dirty (working tree on 1ae8401)".to_string(),
            ak3_commit: AK3_COMMIT.to_string(),
            lunar_commit: "a7bb384c-dirty".to_string(),
            epoch: EPOCH,
        }
    }

    fn unsafe_key(key: &str, suffix: &str, banner: &[&str]) -> UnsafeKey {
        UnsafeKey {
            key: key.to_string(),
            suffix: suffix.to_string(),
            effects: vec![crate::plugin::keys::Effect::ModuleVersionsIgnored],
            banner: banner.iter().map(|l| l.to_string()).collect(),
            selects: vec![format!("core/{key}")],
            plugin: key.replace('_', "-"),
            from: "vendor:lunar".to_string(),
            commit: None,
            doc: None,
        }
    }

    fn forceload() -> PackageSpec {
        PackageSpec {
            unsafe_keys: vec![unsafe_key(
                "force_module_load",
                "forceload",
                &[
                    "Modversions and vermagic checks are disabled.",
                    "Use this build only on devices that need it.",
                ],
            )],
            ..spec()
        }
    }

    fn ogki() -> PackageSpec {
        PackageSpec {
            line: Flavor::Ogki,
            prefix: "LunarKernel-OGKI".to_string(),
            install_warning: Some("Only for OnePlus devices. It's not for others.".to_string()),
            ..spec()
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/package-unit-tests")
            .join(name);
        if dir.exists() {
            crate::infra::home::remove_tree(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, relative: &str, data: &str, mode: u32) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn fake_ak3(root: &Path) {
        put(root, "anykernel.sh", "# upstream sample\n", 0o755);
        put(root, "LICENSE", "license text\n", 0o644);
        put(root, "README.md", "readme\n", 0o644);
        put(root, ".gitignore", "x\n", 0o644);
        put(root, ".github/FUNDING.yml", "x\n", 0o644);
        put(root, ".git/config", "x\n", 0o644);
        put(root, "modules/system/lib/modules/placeholder", "", 0o644);
        put(root, "patch/placeholder", "", 0o644);
        put(root, "ramdisk/placeholder", "", 0o644);
        put(root, "Image.gz-dtb", "sample kernel\n", 0o644);
        put(root, "zImage", "sample kernel\n", 0o644);
        put(
            root,
            "META-INF/com/google/android/update-binary",
            "#!/bin/sh\n",
            0o755,
        );
        put(
            root,
            "META-INF/com/google/android/updater-script",
            "#x\n",
            0o644,
        );
        put(root, "tools/ak3-core.sh", "core\n", 0o755);
        put(root, "tools/busybox", "elf\n", 0o755);
        put(root, "tools/notes.txt", "notes\n", 0o644);
    }

    fn paths(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn gki_script_follows_the_upstream_template() {
        let script = render_script(&spec()).unwrap();
        for line in [
            "properties() { '\nkernel.string=LunarKernel 2026.10.1\n",
            "do.devicecheck=0\n",
            "do.modules=0\n",
            "do.systemless=0\n",
            "do.cleanup=1\n",
            "do.cleanuponabort=0\n",
            "device.name1=\n",
            "device.name5=\n",
            "supported.versions=\n",
            "'; } # end properties\n",
            "BLOCK=boot;\n",
            "IS_SLOT_DEVICE=auto;\n",
            "RAMDISK_COMPRESSION=auto;\n",
            "PATCH_VBMETA_FLAG=auto;\n",
            "\n. tools/ak3-core.sh;\n",
            "\nsplit_boot;",
            "\nflash_boot;",
            "ui_print 'LunarKernel GKI 2026.10.1';\n",
            "ui_print 'Source: android14-6.1';\n",
            "ui_print 'Kernel release: 6.1.138-android14-11-lunar-2026.10.1';\n",
        ] {
            assert!(script.contains(line), "missing {line:?} in\n{script}");
        }
        assert!(!script.contains("WARNING"));
        assert!(!script.contains("dump_boot"));
        assert!(!script.contains("write_boot"));
        let include = script.find(". tools/ak3-core.sh;").unwrap();
        assert!(script.find("ui_print").unwrap() > include);
        assert!(script.find("split_boot;").unwrap() > script.rfind("ui_print").unwrap());
        assert_eq!(script, render_script(&spec()).unwrap());
    }

    #[test]
    fn forceload_script_warns_about_disabled_checks() {
        let script = render_script(&forceload()).unwrap();
        assert!(
            script.contains("ui_print 'WARNING: unsafe option force_module_load is enabled.';\n")
        );
        assert!(script.contains("ui_print 'Modversions and vermagic checks are disabled.';\n"));
        assert!(script.find("Kernel release").unwrap() < script.find("WARNING").unwrap());
        let other = PackageSpec {
            unsafe_keys: vec![unsafe_key("something_else", "other", &[])],
            ..spec()
        };
        let script = render_script(&other).unwrap();
        assert!(script.contains("WARNING: unsafe option something_else is enabled."));
        assert!(!script.contains("vermagic"));
    }

    #[test]
    fn ogki_script_prints_the_install_warning_first_and_quotes_it() {
        let lines = banner_lines(&ogki());
        assert_eq!(lines[0], "Only for OnePlus devices. It's not for others.");
        assert_eq!(lines[2], "LunarKernel OGKI 2026.10.1");
        let script = render_script(&ogki()).unwrap();
        let warning = script
            .find("ui_print 'Only for OnePlus devices. It'\\''s not for others.';")
            .unwrap();
        assert!(warning < script.find("ui_print 'LunarKernel OGKI").unwrap());
        assert!(script.find("tools/ak3-core.sh").unwrap() < warning);
        let multiline = PackageSpec {
            install_warning: Some("one\n two\t three".to_string()),
            ..ogki()
        };
        assert_eq!(banner_lines(&multiline)[0], "one two three");
        assert!(banner_lines(&spec())[0].starts_with("LunarKernel GKI"));
    }

    #[test]
    fn script_rejects_unsafe_kernel_strings() {
        for bad in ["It's", "two\nlines", "caf\u{e9}"] {
            let spec = PackageSpec {
                kernel_string: bad.to_string(),
                ..spec()
            };
            assert!(render_script(&spec).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn package_names_follow_the_naming_rules() {
        assert_eq!(
            package_name(&spec()).unwrap(),
            "LunarKernel-GKI-2026.10.1-android14-6.1.zip"
        );
        assert_eq!(
            package_name(&forceload()).unwrap(),
            "LunarKernel-GKI-2026.10.1-android14-6.1-forceload.zip"
        );
        assert_eq!(
            package_name(&ogki()).unwrap(),
            "LunarKernel-OGKI-2026.10.1-android14-6.1.zip"
        );
        let beta = PackageSpec {
            version: "2026.10.1-beta.2".to_string(),
            source_id: "oneplus-sm8650-android14-6.1".to_string(),
            ..ogki()
        };
        assert_eq!(
            package_name(&beta).unwrap(),
            "LunarKernel-OGKI-2026.10.1-beta.2-oneplus-sm8650-android14-6.1.zip"
        );
        let bad = PackageSpec {
            prefix: "a/b".to_string(),
            version: "1 2".to_string(),
            ..spec()
        };
        let err = package_name(&bad).unwrap_err().to_string();
        assert!(
            err.contains("package_prefix") && err.contains("version"),
            "{err}"
        );
        // Suffixes follow the key names, not the suffixes.
        let two = PackageSpec {
            unsafe_keys: vec![
                unsafe_key("b_key", "aaa", &[]),
                unsafe_key("a_key", "zzz", &[]),
            ],
            ..spec()
        };
        assert_eq!(
            package_name(&two).unwrap(),
            "LunarKernel-GKI-2026.10.1-android14-6.1-zzz-aaa.zip"
        );
    }

    #[test]
    fn unsupported_images_are_config_errors() {
        assert!(check_image(Ak3Image::Image).is_ok());
        for image in [Ak3Image::ImageGz, Ak3Image::ImageLz4] {
            let err = check_image(image).unwrap_err().to_string();
            assert!(err.contains("not supported yet"), "{err}");
            assert!(err.contains(image.file_name()), "{err}");
        }
    }

    #[test]
    fn exclusion_rules() {
        for path in [
            ".git/config",
            ".github/FUNDING.yml",
            ".gitignore",
            "tools/.gitkeep",
            "ramdisk/placeholder",
            "modules/system/lib/modules/placeholder",
            "anykernel.sh",
            "README.md",
            "Image",
            "Image.gz-dtb",
            "zImage",
        ] {
            assert!(excluded(path), "{path}");
        }
        for path in [
            "LICENSE",
            "tools/ak3-core.sh",
            "tools/busybox",
            "META-INF/com/google/android/update-binary",
            "tools/Image.txt",
            "docs/README.md",
        ] {
            assert!(!excluded(path), "{path}");
        }
    }

    #[test]
    fn entries_are_sorted_filtered_and_keep_upstream_exec_bits() {
        let dir = tmp("entries");
        let ak3 = dir.join("ak3");
        fake_ak3(&ak3);
        let image = dir.join("Image");
        fs::write(&image, "kernel\n").unwrap();
        let entries = collect_entries(&ak3, &image, "#!script\n").unwrap();
        assert_eq!(
            paths(&entries),
            [
                "Image",
                "LICENSE",
                "META-INF/com/google/android/update-binary",
                "META-INF/com/google/android/updater-script",
                "anykernel.sh",
                "tools/ak3-core.sh",
                "tools/busybox",
                "tools/notes.txt",
            ]
        );
        let exec: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e.path.as_str(), e.executable))
            .collect();
        assert!(exec.contains(&("anykernel.sh", true)));
        assert!(exec.contains(&("tools/busybox", true)));
        assert!(exec.contains(&("META-INF/com/google/android/update-binary", true)));
        assert!(exec.contains(&("Image", false)));
        assert!(exec.contains(&("LICENSE", false)));
        assert!(exec.contains(&("tools/notes.txt", false)));
        let script = entries.iter().find(|e| e.path == "anykernel.sh").unwrap();
        assert_eq!(script.source, EntrySource::Bytes(b"#!script\n".to_vec()));

        fs::remove_file(ak3.join("LICENSE")).unwrap();
        let err = collect_entries(&ak3, &image, "x").unwrap_err().to_string();
        assert!(err.contains("LICENSE"), "{err}");
    }

    #[test]
    fn zip_time_uses_utc_fields_and_clamps_to_1980() {
        let time = zip_time(EPOCH).unwrap();
        assert_eq!(
            (
                time.year(),
                time.month(),
                time.day(),
                time.hour(),
                time.minute(),
                time.second()
            ),
            (2025, 6, 12, 8, 41, 16)
        );
        let early = zip_time(0).unwrap();
        assert_eq!((early.year(), early.month(), early.day()), (1980, 1, 1));
    }

    fn build_zip(dir: &Path, name: &str, spec: &PackageSpec) -> Vec<u8> {
        let ak3 = dir.join("ak3");
        let image = dir.join("Image");
        let entries = collect_entries(&ak3, &image, &render_script(spec).unwrap()).unwrap();
        let path = dir.join(name);
        let file = fs::File::create(&path).unwrap();
        write_zip(file, &entries, spec.epoch, &render_comment(spec)).unwrap();
        fs::read(path).unwrap()
    }

    #[test]
    fn zip_is_byte_for_byte_reproducible() {
        let dir = tmp("zip");
        fake_ak3(&dir.join("ak3"));
        fs::write(dir.join("Image"), vec![7u8; 200_000]).unwrap();
        let first = build_zip(&dir, "a.zip", &spec());

        let later = SystemTime::now() + Duration::from_secs(3600);
        for entry in ["Image", "ak3/LICENSE", "ak3/tools/busybox"] {
            fs::File::options()
                .write(true)
                .open(dir.join(entry))
                .unwrap()
                .set_modified(later)
                .unwrap();
        }
        let second = build_zip(&dir, "b.zip", &spec());
        assert_eq!(first, second);

        let mut archive = ZipArchive::new(Cursor::new(first)).unwrap();
        let mut names = Vec::new();
        for index in 0..archive.len() {
            let file = archive.by_index(index).unwrap();
            let name = file.name().unwrap().to_string();
            names.push(name.clone());
            let expected_mode = match name.as_str() {
                "anykernel.sh"
                | "tools/ak3-core.sh"
                | "tools/busybox"
                | "META-INF/com/google/android/update-binary" => 0o755,
                _ => 0o644,
            };
            assert_eq!(
                file.unix_mode().map(|m| m & 0o7777),
                Some(expected_mode),
                "{name}"
            );
            assert_eq!(file.compression(), CompressionMethod::Deflated);
            let time = file.last_modified().unwrap();
            assert_eq!(
                (time.year(), time.month(), time.day()),
                (2025, 6, 12),
                "{name}"
            );
            assert_eq!(
                (time.hour(), time.minute(), time.second()),
                (8, 41, 16),
                "{name}"
            );
            assert!(
                file.extra_data().as_deref().is_none_or(<[u8]>::is_empty),
                "{name}"
            );
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert!(names.contains(&"LICENSE".to_string()));
        assert!(names.iter().all(|n| !n.ends_with('/')));
    }

    #[test]
    fn zip_differs_when_inputs_differ() {
        let dir = tmp("zip-diff");
        fake_ak3(&dir.join("ak3"));
        fs::write(dir.join("Image"), "one").unwrap();
        let first = build_zip(&dir, "a.zip", &spec());
        fs::write(dir.join("Image"), "two").unwrap();
        assert_ne!(first, build_zip(&dir, "b.zip", &spec()));
        assert_ne!(
            build_zip(&dir, "c.zip", &forceload()),
            build_zip(&dir, "d.zip", &spec())
        );
    }

    #[test]
    fn comment_lists_the_build_and_is_ascii() {
        let comment = render_comment(&forceload());
        assert!(comment.is_ascii());
        for line in [
            "LunarKernel GKI 2026.10.1\n",
            "line: gki\n",
            "version: 2026.10.1\n",
            "source: android14-6.1\n",
            "tag: android14-6.1-2025-06_r17 (b736d0489dcde491f3fb9e8a1ab814845924f1f7)\n",
            "kernel release: 6.1.138-android14-11-lunar-2026.10.1\n",
            "features: lunar_hooks (builtin), lunar_info (module)\n",
            "unsafe: force_module_load\n",
            "toolchain: clang r487747c\n",
            "vendor: dirty (working tree on 1ae8401)\n",
            "ak3: 020dfeccf9d7e962a48400fc94d3e451df92eead\n",
            "lunar: a7bb384c-dirty\n",
        ] {
            assert!(comment.contains(line), "missing {line:?} in\n{comment}");
        }
        let plain = render_comment(&PackageSpec {
            features: Vec::new(),
            install_warning: Some("caf\u{e9}".to_string()),
            kernel_string: "Lunar".to_string(),
            ..spec()
        });
        assert!(plain.contains("features: none\n") && plain.contains("unsafe: none\n"));
        assert!(plain.is_ascii());

        let dir = tmp("comment");
        fake_ak3(&dir.join("ak3"));
        fs::write(dir.join("Image"), "k").unwrap();
        let bytes = build_zip(&dir, "a.zip", &forceload());
        let archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(archive.comment(), comment.as_bytes());
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("$x `y` \"z\""), "'$x `y` \"z\"'");
    }
}
