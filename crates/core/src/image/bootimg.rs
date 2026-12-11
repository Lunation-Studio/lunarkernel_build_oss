// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::device::modules::{MODULE_SUFFIX, file_name};
use crate::image::compress::{self, Compression};
use crate::image::cpio;

pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
pub const VENDOR_BOOT_MAGIC: &[u8; 8] = b"VNDRBOOT";
const BOOT_PAGE_SIZE: usize = 4096;
const VENDOR_V3_HEADER_SIZE: usize = 2112;
const VENDOR_V4_HEADER_SIZE: usize = 2128;
const VENDOR_TABLE_ENTRY_MIN: usize = 4 + 4 + 4 + 32;
const VENDOR_NAME_SIZE: usize = 32;
const BOOT_CMDLINE: std::ops::Range<usize> = 44..44 + 1536;
const VENDOR_CMDLINE: std::ops::Range<usize> = 28..28 + 2048;
const VENDOR_BOOTCONFIG_SIZE_OFFSET: usize = 2124;
const VERSION_MARKER: &[u8] = b"Linux version ";
const MODULES_PREFIX: &str = "lib/modules/";
const MODULE_LIST_PREFIX: &str = "modules.";
const BINARY_INDEX_SUFFIX: &str = ".bin";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kmi {
    pub branch: String,
    pub generation: u32,
}

impl Kmi {
    pub fn from_release(release: &str) -> Option<Self> {
        let parts: Vec<&str> = release.split('-').collect();
        let mut numbers = parts.first()?.split('.');
        let (major, minor) = (numbers.next()?, numbers.next()?);
        if major.parse::<u32>().is_err() || minor.parse::<u32>().is_err() {
            return None;
        }
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        parts.windows(2).find_map(|pair| {
            let android = pair[0].strip_prefix("android")?;
            digits(android).then_some(())?;
            digits(pair[1]).then_some(())?;
            Some(Kmi {
                branch: format!("{}-{major}.{minor}", pair[0]),
                generation: pair[1].parse().ok()?,
            })
        })
    }

    pub fn label(&self) -> String {
        format!("{}:{}", self.branch, self.generation)
    }
}

fn le32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .with_context(|| format!("image is truncated at offset {offset}"))?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
}

fn align(value: usize, page: usize) -> usize {
    value.div_ceil(page) * page
}

pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut from = 0;
    while let Some(found) = haystack[from..].iter().position(|b| *b == first) {
        let at = from + found;
        if haystack.get(at..at + needle.len()) == Some(needle) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

pub fn kernel_release(kernel: &[u8]) -> Option<String> {
    let mut from = 0;
    while let Some(found) = find(&kernel[from..], VERSION_MARKER) {
        let start = from + found + VERSION_MARKER.len();
        let text = &kernel[start..kernel.len().min(start + 256)];
        if text.first().is_some_and(u8::is_ascii_digit) {
            let end = text
                .iter()
                .position(|b| !(b.is_ascii_graphic()))
                .unwrap_or(text.len());
            return Some(String::from_utf8_lossy(&text[..end]).into_owned());
        }
        from = start;
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootInfo {
    pub header_version: u32,
    pub kernel_compression: Compression,
    pub kernel_size: usize,
    pub kernel_release: Option<String>,
    pub kmi: Option<Kmi>,
}

pub fn boot_kernel(data: &[u8]) -> Result<(u32, Compression, Vec<u8>)> {
    if !data.starts_with(BOOT_MAGIC) {
        bail!("not an Android boot image (missing ANDROID! magic)");
    }
    let version = le32(data, 40)?;
    if !(3..=4).contains(&version) {
        bail!("boot image header version {version} is not supported (only versions 3 and 4)");
    }
    let kernel_size = le32(data, 8)? as usize;
    let kernel = data
        .get(BOOT_PAGE_SIZE..BOOT_PAGE_SIZE + kernel_size)
        .context("boot image is truncated inside the kernel")?;
    let (compression, plain) = compress::decompress(kernel, compress::DEFAULT_LIMIT)
        .context("cannot unpack the boot image kernel")?;
    Ok((version, compression, plain))
}

fn header_string(data: &[u8], field: std::ops::Range<usize>) -> Result<String> {
    let bytes = data.get(field.clone()).with_context(|| {
        format!(
            "image is truncated inside the header at offset {}",
            field.start
        )
    })?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// The kernel command line in a version 3 or 4 boot image header.
pub fn boot_cmdline(data: &[u8]) -> Result<String> {
    if !data.starts_with(BOOT_MAGIC) {
        bail!("not an Android boot image (missing ANDROID! magic)");
    }
    let version = le32(data, 40)?;
    if !(3..=4).contains(&version) {
        bail!("boot image header version {version} is not supported (only versions 3 and 4)");
    }
    header_string(data, BOOT_CMDLINE)
}

pub fn parse_boot(data: &[u8]) -> Result<BootInfo> {
    let (version, compression, plain) = boot_kernel(data)?;
    let release = kernel_release(&plain);
    Ok(BootInfo {
        header_version: version,
        kernel_compression: compression,
        kernel_size: plain.len(),
        kmi: release.as_deref().and_then(Kmi::from_release),
        kernel_release: release,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RamdiskInfo {
    pub index: usize,
    pub kind: u32,
    pub name: String,
    pub size: usize,
    pub compression: Compression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorBoot {
    pub header_version: u32,
    pub ramdisks: Vec<RamdiskInfo>,
    /// Module files and lists keyed by their path below lib/modules/, as the bootloader lays the
    /// ramdisks out: one tree, a later ramdisk replacing a file of the same path.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Directories directly below lib/modules/ (also the empty ones)
    pub dirs: BTreeSet<String>,
    /// The kernel command line of the header
    pub cmdline: String,
    /// The DTB section: one or more device trees written back to back
    pub dtb: Vec<u8>,
    /// The bootconfig section (version 4 only)
    pub bootconfig: String,
}

/// The kernel that will load the vendor ramdisk modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleKernel<'a> {
    /// `uname -r` of the kernel
    pub release: &'a str,
    /// Directory suffix first-stage init uses for the page size: "" (4K), "_16k" or "_64k"
    pub page_suffix: &'static str,
}

/// Page size suffix of a kernel: from CONFIG_ARM64_{16K,64K}_PAGES of its embedded config when
/// there is one, else from a -16k / -64k ending of the release.
pub fn page_size_suffix(config: Option<&str>, release: &str) -> &'static str {
    if let Some(config) = config {
        let set = |name: &str| {
            config
                .lines()
                .any(|line| line.trim() == format!("{name}=y"))
        };
        return if set("CONFIG_ARM64_64K_PAGES") {
            "_64k"
        } else if set("CONFIG_ARM64_16K_PAGES") {
            "_16k"
        } else {
            ""
        };
    }
    if release.ends_with("-64k") {
        "_64k"
    } else if release.ends_with("-16k") {
        "_16k"
    } else {
        ""
    }
}

/// Page size suffix of a lib/modules directory name, as first-stage init reads it.
fn dir_page_suffix(dir: &str) -> &'static str {
    if dir.ends_with("_16k") {
        "_16k"
    } else if dir.ends_with("_64k") {
        "_64k"
    } else {
        ""
    }
}

fn major_minor(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor_text = parts.next()?;
    let digits = minor_text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(minor_text.len());
    Some((major, minor_text[..digits].parse().ok()?))
}

/// The vendor ramdisk modules one kernel loads, flattened to file names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorModules {
    /// Version directory below lib/modules/ the modules come from (None: lib/modules/ itself)
    pub dir: Option<String>,
    /// Version directories left out
    pub skipped: Vec<String>,
    pub files: BTreeMap<String, Vec<u8>>,
}

/// Picks the module directory of a vendor ramdisk the way first-stage init does (system/core
/// init/first_stage_init.cpp, LoadKernelModules): a directory named `uname -r` + page suffix wins
/// (when it has no module, lib/modules/ itself is used and no other version directory is tried);
/// else the sorted version directories of the kernel's major.minor whose page suffix is empty or
/// matches, the first one with modules; else lib/modules/ itself without the version directories.
/// Without a kernel the choice is only made when there are no version directories. Two different
/// files of the same name in the chosen tree are an error, not a silent replacement.
pub fn vendor_modules(boot: &VendorBoot, kernel: Option<ModuleKernel>) -> Result<VendorModules> {
    let files = &boot.files;
    let is_version_dir = |name: &str| major_minor(name).is_some();
    let version_dirs: Vec<&str> = files
        .keys()
        .filter_map(|path| path.split_once('/').map(|(dir, _)| dir))
        .chain(boot.dirs.iter().map(String::as_str))
        .filter(|dir| is_version_dir(dir))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let has_modules = |dir: &str| {
        files
            .keys()
            .any(|path| path.starts_with(&format!("{dir}/")) && path.ends_with(MODULE_SUFFIX))
    };
    let chosen = match kernel {
        None if version_dirs.is_empty() => None,
        None => bail!(
            "the vendor ramdisk has module version directories ({}); pass the boot image too so the directory is chosen for its kernel",
            version_dirs.join(", ")
        ),
        Some(kernel) => {
            let exact = format!("{}{}", kernel.release, kernel.page_suffix);
            if version_dirs.contains(&exact.as_str()) {
                // init uses only this directory; when nothing loads from it, lib/modules/ itself
                has_modules(&exact).then_some(exact)
            } else {
                let wanted = major_minor(kernel.release);
                version_dirs
                    .iter()
                    .filter(|dir| {
                        let suffix = dir_page_suffix(dir);
                        (suffix.is_empty() || suffix == kernel.page_suffix)
                            && wanted.is_some()
                            && major_minor(dir) == wanted
                    })
                    .find(|dir| has_modules(dir))
                    .map(|dir| (*dir).to_string())
            }
        }
    };
    let mut selected = BTreeMap::new();
    for (path, data) in files {
        let top = path.split_once('/').map(|(dir, _)| dir);
        let keep = match (&chosen, top) {
            (Some(chosen), Some(top)) => top == chosen,
            (Some(_), None) => false,
            (None, Some(top)) => !is_version_dir(top),
            (None, None) => true,
        };
        if !keep {
            continue;
        }
        let name = file_name(path);
        match selected.get(name) {
            Some(existing) if existing != data => bail!(
                "the vendor ramdisk has two different files named {name}; module files must have unique names"
            ),
            _ => {
                selected.insert(name.to_string(), data.clone());
            }
        }
    }
    let skipped = version_dirs
        .iter()
        .filter(|dir| chosen.as_deref() != Some(**dir))
        .map(|dir| (*dir).to_string())
        .collect();
    Ok(VendorModules {
        dir: chosen,
        skipped,
        files: selected,
    })
}

/// A cpio member name without empty and "." components ("./lib//modules/./a.ko" -> "lib/modules/a.ko").
fn normalize_path(path: &str) -> String {
    path.split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

pub fn is_module_file(path: &str) -> bool {
    let path = normalize_path(path);
    let Some(rest) = path.strip_prefix(MODULES_PREFIX) else {
        return false;
    };
    let name = file_name(rest);
    name.ends_with(MODULE_SUFFIX)
        || (name.starts_with(MODULE_LIST_PREFIX) && !name.ends_with(BINARY_INDEX_SUFFIX))
}

fn module_dir(path: &str) -> Option<String> {
    let path = normalize_path(path);
    let rest = path.strip_prefix(MODULES_PREFIX)?;
    let top = rest.split('/').next()?;
    (!top.is_empty()).then(|| top.to_string())
}

fn ramdisk_modules(
    plain: &[u8],
    files: &mut BTreeMap<String, Vec<u8>>,
    dirs: &mut BTreeSet<String>,
) -> Result<()> {
    let entries = cpio::parse_newc(plain, &mut |name, mode| match mode & 0o170000 {
        0o100000 => is_module_file(name),
        0o040000 => module_dir(name).is_some(),
        _ => false,
    })?;
    for entry in entries {
        if entry.mode & 0o170000 == 0o040000 {
            dirs.extend(module_dir(&entry.name));
            continue;
        }
        let path = normalize_path(&entry.name);
        let rest = path.strip_prefix(MODULES_PREFIX).unwrap_or(&path);
        files.insert(rest.to_string(), entry.data);
    }
    Ok(())
}

pub fn parse_vendor_boot(data: &[u8]) -> Result<VendorBoot> {
    if !data.starts_with(VENDOR_BOOT_MAGIC) {
        bail!("not a vendor boot image (missing VNDRBOOT magic)");
    }
    let version = le32(data, 8)?;
    if !(3..=4).contains(&version) {
        bail!("vendor boot header version {version} is not supported (only versions 3 and 4)");
    }
    let page = le32(data, 12)? as usize;
    if page == 0 || !page.is_power_of_two() {
        bail!("vendor boot page size {page} is not valid");
    }
    let ramdisk_size = le32(data, 24)? as usize;
    let header_size = le32(data, 2096)? as usize;
    let minimum = if version == 4 {
        VENDOR_V4_HEADER_SIZE
    } else {
        VENDOR_V3_HEADER_SIZE
    };
    if header_size < minimum {
        bail!("vendor boot header size {header_size} is too small for version {version}");
    }
    let dtb_size = le32(data, 2100)? as usize;
    let cmdline = header_string(data, VENDOR_CMDLINE)?;
    let ramdisk_start = align(header_size, page);
    let section = data
        .get(ramdisk_start..ramdisk_start + ramdisk_size)
        .context("vendor boot image is truncated inside the vendor ramdisk")?;
    let dtb_start = ramdisk_start + align(ramdisk_size, page);
    let dtb = data
        .get(dtb_start..dtb_start + dtb_size)
        .context("vendor boot image is truncated inside the DTB")?
        .to_vec();
    let mut table: Vec<(u32, usize, usize, String)> = Vec::new();
    let mut bootconfig = String::new();
    if version == 4 {
        let table_size = le32(data, 2112)? as usize;
        let count = le32(data, 2116)? as usize;
        let entry_size = le32(data, 2120)? as usize;
        if count > 0 && entry_size < VENDOR_TABLE_ENTRY_MIN {
            bail!("vendor ramdisk table entry size {entry_size} is too small");
        }
        if count
            .checked_mul(entry_size)
            .is_none_or(|total| total > table_size)
        {
            bail!("vendor ramdisk table does not fit in its {table_size} bytes");
        }
        let table_start = dtb_start + align(dtb_size, page);
        let raw = data
            .get(table_start..table_start + table_size)
            .context("vendor boot image is truncated inside the vendor ramdisk table")?;
        let bootconfig_size = le32(data, VENDOR_BOOTCONFIG_SIZE_OFFSET)? as usize;
        let bootconfig_start = table_start + align(table_size, page);
        let raw_bootconfig = data
            .get(bootconfig_start..bootconfig_start + bootconfig_size)
            .context("vendor boot image is truncated inside the bootconfig")?;
        let end = raw_bootconfig
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(raw_bootconfig.len());
        bootconfig = String::from_utf8_lossy(&raw_bootconfig[..end]).into_owned();
        for index in 0..count {
            let entry = &raw[index * entry_size..(index + 1) * entry_size];
            let name = &entry[12..12 + VENDOR_NAME_SIZE];
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            table.push((
                le32(entry, 8)?,
                le32(entry, 4)? as usize,
                le32(entry, 0)? as usize,
                String::from_utf8_lossy(&name[..end]).into_owned(),
            ));
        }
    } else {
        table.push((0, 0, ramdisk_size, String::new()));
    }
    let mut ramdisks = Vec::new();
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    for (index, (kind, offset, size, name)) in table.into_iter().enumerate() {
        let compressed = offset
            .checked_add(size)
            .and_then(|end| section.get(offset..end))
            .with_context(|| format!("vendor ramdisk {index} lies outside the ramdisk section"))?;
        let (compression, plain) = compress::decompress(compressed, compress::DEFAULT_LIMIT)
            .with_context(|| format!("cannot unpack vendor ramdisk {index}"))?;
        ramdisk_modules(&plain, &mut files, &mut dirs)
            .with_context(|| format!("cannot read the cpio archive of vendor ramdisk {index}"))?;
        ramdisks.push(RamdiskInfo {
            index,
            kind,
            name,
            size,
            compression,
        });
    }
    Ok(VendorBoot {
        header_version: version,
        ramdisks,
        files,
        dirs,
        cmdline,
        dtb,
        bootconfig,
    })
}

#[cfg(test)]
pub(crate) mod synth {
    use super::*;

    pub const FILE: u32 = 0o100644;

    pub fn kernel_image(release: &str) -> Vec<u8> {
        let mut image = vec![0u8; 64];
        image[56..60].copy_from_slice(b"ARMd");
        image.extend(b"Linux version %s (%s) (%s) %s\n\0");
        image.extend(
            format!("Linux version {release} (build-user@build-host) (clang) #1 SMP\n").bytes(),
        );
        image.extend([0u8; 100]);
        image
    }

    pub fn boot_v4(kernel: &[u8]) -> Vec<u8> {
        boot_v4_cmdline(kernel, "")
    }

    pub fn boot_v4_cmdline(kernel: &[u8], cmdline: &str) -> Vec<u8> {
        let mut header = vec![0u8; BOOT_PAGE_SIZE];
        header[BOOT_CMDLINE.start..BOOT_CMDLINE.start + cmdline.len()]
            .copy_from_slice(cmdline.as_bytes());
        header[..8].copy_from_slice(BOOT_MAGIC);
        header[8..12].copy_from_slice(&(kernel.len() as u32).to_le_bytes());
        header[20..24].copy_from_slice(&1584u32.to_le_bytes());
        header[40..44].copy_from_slice(&4u32.to_le_bytes());
        let mut image = header;
        image.extend(kernel);
        image.resize(align(image.len(), BOOT_PAGE_SIZE), 0);
        image
    }

    pub fn boot_with_version(version: u32) -> Vec<u8> {
        let mut image = boot_v4(b"");
        image[40..44].copy_from_slice(&version.to_le_bytes());
        image
    }

    pub fn vendor_boot_v4(ramdisks: &[(u32, &str, Vec<u8>)]) -> Vec<u8> {
        vendor_boot_v4_full(ramdisks, "", b"", "")
    }

    /// A version 4 vendor boot image with a command line, a DTB section and a bootconfig.
    pub fn vendor_boot_v4_full(
        ramdisks: &[(u32, &str, Vec<u8>)],
        cmdline: &str,
        dtb: &[u8],
        bootconfig: &str,
    ) -> Vec<u8> {
        let page = 4096usize;
        let mut section = Vec::new();
        let mut table = Vec::new();
        for (kind, name, bytes) in ramdisks {
            table.extend((bytes.len() as u32).to_le_bytes());
            table.extend((section.len() as u32).to_le_bytes());
            table.extend(kind.to_le_bytes());
            let mut field = name.as_bytes().to_vec();
            field.resize(VENDOR_NAME_SIZE, 0);
            table.extend(field);
            table.extend([0u8; 64]);
            section.extend(bytes);
        }
        let mut header = vec![0u8; page];
        header[..8].copy_from_slice(VENDOR_BOOT_MAGIC);
        header[8..12].copy_from_slice(&4u32.to_le_bytes());
        header[12..16].copy_from_slice(&(page as u32).to_le_bytes());
        header[24..28].copy_from_slice(&(section.len() as u32).to_le_bytes());
        header[2096..2100].copy_from_slice(&(VENDOR_V4_HEADER_SIZE as u32).to_le_bytes());
        header[2112..2116].copy_from_slice(&(table.len() as u32).to_le_bytes());
        header[2116..2120].copy_from_slice(&(ramdisks.len() as u32).to_le_bytes());
        header[2120..2124].copy_from_slice(&108u32.to_le_bytes());
        header[VENDOR_CMDLINE.start..VENDOR_CMDLINE.start + cmdline.len()]
            .copy_from_slice(cmdline.as_bytes());
        header[2100..2104].copy_from_slice(&(dtb.len() as u32).to_le_bytes());
        header[2124..2128].copy_from_slice(&(bootconfig.len() as u32).to_le_bytes());
        let mut image = header;
        for part in [&section[..], dtb, &table[..], bootconfig.as_bytes()] {
            image.extend(part.iter());
            image.resize(align(image.len(), page), 0);
        }
        image
    }

    pub fn vendor_boot_v3(ramdisk: &[u8]) -> Vec<u8> {
        let page = 4096usize;
        let mut header = vec![0u8; page];
        header[..8].copy_from_slice(VENDOR_BOOT_MAGIC);
        header[8..12].copy_from_slice(&3u32.to_le_bytes());
        header[12..16].copy_from_slice(&(page as u32).to_le_bytes());
        header[24..28].copy_from_slice(&(ramdisk.len() as u32).to_le_bytes());
        header[2096..2100].copy_from_slice(&(VENDOR_V3_HEADER_SIZE as u32).to_le_bytes());
        let mut image = header;
        image.extend(ramdisk);
        image.resize(align(image.len(), page), 0);
        image
    }
}

#[cfg(test)]
mod tests {
    use super::synth::*;
    use super::*;
    use crate::image::compress::gzip;
    use crate::image::lz4::encode_legacy;

    #[test]
    fn kmi_comes_from_the_release_string() {
        let kmi = Kmi::from_release("6.1.138-android14-11-g965475777129-mi").unwrap();
        assert_eq!(kmi.branch, "android14-6.1");
        assert_eq!(kmi.generation, 11);
        assert_eq!(kmi.label(), "android14-6.1:11");
        assert_eq!(
            Kmi::from_release("5.10.209-android12-9-00001-g1234")
                .unwrap()
                .label(),
            "android12-5.10:9"
        );
        assert_eq!(Kmi::from_release("6.1.99-custom"), None);
        assert_eq!(Kmi::from_release("6.1.99-android14-x"), None);
        assert_eq!(Kmi::from_release("garbage-android14-11"), None);
    }

    #[test]
    fn release_is_found_after_the_format_string() {
        let kernel = kernel_image("6.1.138-android14-11-g965475777129-mi");
        assert_eq!(
            kernel_release(&kernel).as_deref(),
            Some("6.1.138-android14-11-g965475777129-mi")
        );
        assert_eq!(kernel_release(b"Linux version %s only"), None);
        assert_eq!(kernel_release(b"nothing"), None);
    }

    #[test]
    fn boot_image_kernel_may_be_compressed() {
        let kernel = kernel_image("6.1.138-android14-11-gabc-mi");
        for (label, packed) in [
            ("none", kernel.clone()),
            ("gzip", gzip(&kernel)),
            ("lz4-legacy", encode_legacy(&kernel, 64)),
        ] {
            let info = parse_boot(&boot_v4(&packed)).unwrap_or_else(|e| panic!("{label}: {e:#}"));
            assert_eq!(info.header_version, 4);
            assert_eq!(info.kernel_compression.as_str(), label);
            assert_eq!(info.kmi.unwrap().label(), "android14-6.1:11");
            assert_eq!(info.kernel_size, kernel.len());
        }
        let info = parse_boot(&boot_v4(b"no version string here")).unwrap();
        assert_eq!(info.kernel_release, None);
        assert_eq!(info.kmi, None);
    }

    #[test]
    fn unsupported_or_damaged_boot_images_are_rejected() {
        let err = parse_boot(&boot_with_version(2)).unwrap_err().to_string();
        assert!(err.contains("version 2 is not supported"), "{err}");
        assert!(parse_boot(b"garbage").is_err());
        let mut truncated = boot_v4(&kernel_image("6.1.1-android14-1"));
        truncated.truncate(4100);
        assert!(parse_boot(&truncated).is_err());
    }

    fn modules_cpio(extra: &[(&str, &[u8])]) -> Vec<u8> {
        let mut entries: Vec<(&str, u32, &[u8])> = vec![
            ("lib", 0o040755, b""),
            ("lib/modules/a.ko", FILE, b"AAA"),
            ("lib/modules/modules.load", FILE, b"a.ko\n"),
            ("lib/modules/modules.dep.bin", FILE, b"binary"),
            ("first_stage_ramdisk/fstab.qcom", FILE, b"fstab"),
        ];
        entries.extend(extra.iter().map(|(name, data)| (*name, FILE, *data)));
        cpio::newc(&entries)
    }

    #[test]
    fn vendor_boot_v4_with_several_ramdisks() {
        let first = modules_cpio(&[]);
        let second = cpio::newc(&[
            ("./lib/modules/b.ko", FILE, b"BBBB"),
            ("lib/modules/a.ko", FILE, b"A2"),
            ("lib/modules/sub/c.ko", FILE, b"C"),
        ]);
        let image = vendor_boot_v4(&[
            (1, "", encode_legacy(&first, 100)),
            (3, "dlkm", gzip(&second)),
            (
                2,
                "plain",
                cpio::newc(&[("lib/modules/modules.softdep", FILE, b"x")]),
            ),
        ]);
        let boot = parse_vendor_boot(&image).unwrap();
        assert_eq!(boot.header_version, 4);
        let kinds: Vec<(u32, &str, &str)> = boot
            .ramdisks
            .iter()
            .map(|r| (r.kind, r.name.as_str(), r.compression.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                (1, "", "lz4-legacy"),
                (3, "dlkm", "gzip"),
                (2, "plain", "none")
            ]
        );
        let names: Vec<&str> = boot.files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "a.ko",
                "b.ko",
                "modules.load",
                "modules.softdep",
                "sub/c.ko"
            ]
        );
        assert_eq!(boot.files["a.ko"], b"A2");
        assert_eq!(boot.files["modules.load"], b"a.ko\n");
        let selected = vendor_modules(&boot, None).unwrap();
        assert_eq!(selected.dir, None);
        let names: Vec<&str> = selected.files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["a.ko", "b.ko", "c.ko", "modules.load", "modules.softdep"]
        );
    }

    const R4K: &str = "6.18.21-android17-5-g1d099fcb35e0-ab1-4k";
    const VENDOR: &str = "6.18.21-android17-5-gacf29465d193-mi-16k_16k";

    fn tree(entries: &[(&str, &[u8])]) -> VendorBoot {
        VendorBoot {
            header_version: 4,
            ramdisks: Vec::new(),
            files: entries
                .iter()
                .map(|(path, data)| (path.to_string(), data.to_vec()))
                .collect(),
            dirs: BTreeSet::new(),
            cmdline: String::new(),
            dtb: Vec::new(),
            bootconfig: String::new(),
        }
    }

    fn sixteen_k_tree() -> VendorBoot {
        let flat = format!("{VENDOR}/hwid.ko");
        let load = format!("{VENDOR}/modules.load");
        tree(&[
            ("hwid.ko", b"4K"),
            ("modules.load", b"hwid.ko\n"),
            (flat.as_str(), b"16K"),
            (load.as_str(), b"hwid.ko\n"),
        ])
    }

    #[test]
    fn vendor_modules_follow_the_page_size_of_the_kernel() {
        let files = sixteen_k_tree();
        let four = ModuleKernel {
            release: R4K,
            page_suffix: "",
        };
        let selected = vendor_modules(&files, Some(four)).unwrap();
        assert_eq!(selected.dir, None);
        assert_eq!(selected.skipped, [VENDOR]);
        assert_eq!(selected.files["hwid.ko"], b"4K");
        let sixteen = ModuleKernel {
            release: "6.18.21-android17-5-g1d099fcb35e0-ab1-16k",
            page_suffix: "_16k",
        };
        let selected = vendor_modules(&files, Some(sixteen)).unwrap();
        assert_eq!(selected.dir.as_deref(), Some(VENDOR));
        assert!(selected.skipped.is_empty());
        assert_eq!(selected.files["hwid.ko"], b"16K");
        assert_eq!(selected.files.len(), 2);
        let err = vendor_modules(&files, None).unwrap_err().to_string();
        assert!(err.contains("pass the boot image"), "{err}");
    }

    #[test]
    fn vendor_modules_prefer_the_exact_release_directory() {
        let exact = format!("{R4K}/a.ko");
        let other = "6.18-gki/a.ko";
        let older = "6.12.1/a.ko";
        let files = tree(&[
            ("a.ko", b"flat"),
            (other, b"gki"),
            (older, b"old"),
            (exact.as_str(), b"exact"),
        ]);
        let kernel = ModuleKernel {
            release: R4K,
            page_suffix: "",
        };
        let selected = vendor_modules(&files, Some(kernel)).unwrap();
        assert_eq!(selected.dir.as_deref(), Some(R4K));
        assert_eq!(selected.files["a.ko"], b"exact");
        let files = tree(&[("a.ko", b"flat"), (other, b"gki"), (older, b"old")]);
        let selected = vendor_modules(&files, Some(kernel)).unwrap();
        assert_eq!(selected.dir.as_deref(), Some("6.18-gki"));
        assert_eq!(selected.skipped, ["6.12.1"]);
        assert_eq!(selected.files["a.ko"], b"gki");
    }

    #[test]
    fn an_exact_directory_without_modules_falls_back_to_lib_modules() {
        let kernel = ModuleKernel {
            release: R4K,
            page_suffix: "",
        };
        let list = format!("{R4K}/modules.load");
        let files = tree(&[
            ("a.ko", b"flat"),
            (list.as_str(), b""),
            ("6.18-gki/a.ko", b"gki"),
        ]);
        let selected = vendor_modules(&files, Some(kernel)).unwrap();
        assert_eq!(selected.dir, None);
        assert_eq!(selected.files["a.ko"], b"flat");
        assert_eq!(selected.skipped, ["6.18-gki", R4K]);
        // an empty directory counts too: init still stops at it and then uses lib/modules/
        let mut files = tree(&[("a.ko", b"flat"), ("6.18-gki/a.ko", b"gki")]);
        files.dirs.insert(R4K.to_string());
        let selected = vendor_modules(&files, Some(kernel)).unwrap();
        assert_eq!(selected.dir, None);
        assert_eq!(selected.files["a.ko"], b"flat");
    }

    #[test]
    fn cpio_paths_are_normalized_before_layering() {
        let first = cpio::newc(&[
            ("lib/modules/a.ko", FILE, b"OLD"),
            ("lib/modules/6.18.21-x_16k", 0o040755, b""),
        ]);
        let second = cpio::newc(&[
            ("./lib/modules/./a.ko", FILE, b"NEW"),
            ("lib/modules//6.18.21-x_16k/a.ko", FILE, b"16K"),
            ("lib/modules/6.18.30-empty", 0o040755, b""),
        ]);
        let image = vendor_boot_v4(&[(1, "", first), (0, "16K", second)]);
        let boot = parse_vendor_boot(&image).unwrap();
        let names: Vec<&str> = boot.files.keys().map(String::as_str).collect();
        assert_eq!(names, ["6.18.21-x_16k/a.ko", "a.ko"]);
        assert_eq!(boot.files["a.ko"], b"NEW");
        let dirs: Vec<&str> = boot.dirs.iter().map(String::as_str).collect();
        assert_eq!(dirs, ["6.18.21-x_16k", "6.18.30-empty"]);
        let kernel = ModuleKernel {
            release: R4K,
            page_suffix: "",
        };
        let selected = vendor_modules(&boot, Some(kernel)).unwrap();
        assert_eq!(selected.dir, None);
        assert_eq!(selected.files["a.ko"], b"NEW");
        assert_eq!(selected.skipped, ["6.18.21-x_16k", "6.18.30-empty"]);
    }

    #[test]
    fn vendor_modules_reject_two_different_files_of_one_name() {
        let files = tree(&[("a.ko", b"one"), ("sub/a.ko", b"two")]);
        let err = vendor_modules(&files, None).unwrap_err().to_string();
        assert!(err.contains("two different files named a.ko"), "{err}");
        let files = tree(&[("a.ko", b"same"), ("sub/a.ko", b"same")]);
        assert_eq!(vendor_modules(&files, None).unwrap().files.len(), 1);
    }

    #[test]
    fn page_size_comes_from_the_config_then_the_release() {
        let config = "CONFIG_ARM64_4K_PAGES=y\n# CONFIG_ARM64_16K_PAGES is not set\n";
        assert_eq!(page_size_suffix(Some(config), "6.18.21-x-16k"), "");
        assert_eq!(
            page_size_suffix(Some("CONFIG_ARM64_16K_PAGES=y\n"), "6.18.21-x-4k"),
            "_16k"
        );
        assert_eq!(page_size_suffix(None, "6.18.21-x-16k"), "_16k");
        assert_eq!(page_size_suffix(None, "6.18.21-x-4k"), "");
        assert_eq!(page_size_suffix(None, "6.1.138-android14-11-g9-mi"), "");
    }

    #[test]
    fn vendor_boot_v3_has_a_single_ramdisk() {
        let image = vendor_boot_v3(&gzip(&modules_cpio(&[])));
        let boot = parse_vendor_boot(&image).unwrap();
        assert_eq!(boot.header_version, 3);
        assert_eq!(boot.ramdisks.len(), 1);
        assert_eq!(boot.files.len(), 2);
    }

    #[test]
    fn broken_vendor_boot_images_are_rejected() {
        assert!(parse_vendor_boot(b"VNDRBOOTxxxx").is_err());
        assert!(parse_vendor_boot(&boot_v4(b"")).is_err());
        let mut image = vendor_boot_v3(&modules_cpio(&[]));
        image[8..12].copy_from_slice(&2u32.to_le_bytes());
        let err = parse_vendor_boot(&image).unwrap_err().to_string();
        assert!(err.contains("version 2 is not supported"), "{err}");
        let mut xz = vec![0xfd, b'7', b'z', b'X', b'Z', 0];
        xz.resize(64, 1);
        let err = format!("{:#}", parse_vendor_boot(&vendor_boot_v3(&xz)).unwrap_err());
        assert!(err.contains("xz compression is not supported"), "{err}");
        let image = vendor_boot_v4(&[(1, "", modules_cpio(&[]))]);
        assert!(parse_vendor_boot(&image[..4100]).is_err());
    }

    #[test]
    fn header_command_lines_dtb_and_bootconfig_are_read() {
        let image = vendor_boot_v4_full(
            &[(1, "", gzip(&modules_cpio(&[])))],
            "console=ttyMSM0 androidboot.hardware=qcom",
            b"\xd0\x0d\xfe\xedDTB",
            "androidboot.a = 1\nandroidboot.b = \"x y\"\n",
        );
        let boot = parse_vendor_boot(&image).unwrap();
        assert_eq!(boot.cmdline, "console=ttyMSM0 androidboot.hardware=qcom");
        assert_eq!(boot.dtb, b"\xd0\x0d\xfe\xedDTB");
        assert_eq!(
            boot.bootconfig,
            "androidboot.a = 1\nandroidboot.b = \"x y\"\n"
        );
        assert_eq!(boot.files.len(), 2);
        let mut short = image.clone();
        let size = image.len() as u32;
        short[2124..2128].copy_from_slice(&size.to_le_bytes());
        assert!(parse_vendor_boot(&short).is_err());
        let v3 = parse_vendor_boot(&vendor_boot_v3(&modules_cpio(&[]))).unwrap();
        assert_eq!((v3.cmdline.as_str(), v3.bootconfig.as_str()), ("", ""));
        assert!(v3.dtb.is_empty());

        let boot = boot_v4_cmdline(b"kernel", "stack_depot_disable=on kasan=off");
        assert_eq!(
            boot_cmdline(&boot).unwrap(),
            "stack_depot_disable=on kasan=off"
        );
        assert_eq!(boot_cmdline(&boot_v4(b"")).unwrap(), "");
        assert!(boot_cmdline(&boot_with_version(2)).is_err());
        assert!(boot_cmdline(b"ANDROID!").is_err());
    }

    #[test]
    fn module_paths_are_selected() {
        assert!(is_module_file("lib/modules/x.ko"));
        assert!(is_module_file("/lib/modules/6.1/kernel/y.ko"));
        assert!(is_module_file("./lib/modules/modules.dep"));
        assert!(!is_module_file("lib/modules/modules.dep.bin"));
        assert!(!is_module_file("lib/firmware/x.ko"));
        assert!(!is_module_file("lib/modules/readme.txt"));
    }
}
