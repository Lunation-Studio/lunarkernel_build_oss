// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::read::MultiGzDecoder;
use flate2::{Compression, GzBuilder};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::device::moduleset::{self, META_FILE, MODULES_DIR, ModuleSetMeta, STOCK_CONFIG_FILE};
use crate::device::verify::PARTITIONS;
use crate::infra::error::ConfigError;
use crate::infra::home::{self, Home};
use crate::source::content;

pub const ARCHIVE_SUFFIX: &str = ".tar.gz";
const STAGING_DIR: &str = "tmp/modules-import";
const BLOCK: usize = 512;
const NAME_FIELD: usize = 100;
const GZIP_OS_UNKNOWN: u8 = 255;
const FILE_MODE: &str = "0000644";
const ZERO_OCTAL_7: &str = "0000000";
const ZERO_OCTAL_11: &str = "00000000000";
const MAX_ENTRIES: usize = 100_000;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entry_bytes: 1 << 30,
            max_total_bytes: 4 << 30,
        }
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PackOutcome {
    pub module_set: String,
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub files: usize,
    pub uncompressed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportOutcome {
    pub module_set: String,
    pub dir: PathBuf,
    pub archive_sha256: String,
    pub files: usize,
    pub bytes: u64,
}

fn octal(value: u64, digits: usize) -> String {
    format!("{value:0digits$o}")
}

fn put(header: &mut [u8; BLOCK], offset: usize, text: &str) {
    header[offset..offset + text.len()].copy_from_slice(text.as_bytes());
}

fn tar_header(name: &str, size: u64) -> Result<[u8; BLOCK]> {
    if name.len() >= NAME_FIELD {
        bail!("{name} is too long for a tar entry name ({NAME_FIELD} bytes)");
    }
    let mut header = [0u8; BLOCK];
    put(&mut header, 0, name);
    put(&mut header, 100, FILE_MODE);
    put(&mut header, 108, ZERO_OCTAL_7);
    put(&mut header, 116, ZERO_OCTAL_7);
    put(&mut header, 124, &octal(size, 11));
    put(&mut header, 136, ZERO_OCTAL_11);
    header[148..156].fill(b' ');
    header[156] = b'0';
    put(&mut header, 257, "ustar");
    put(&mut header, 263, "00");
    put(&mut header, 329, ZERO_OCTAL_7);
    put(&mut header, 337, ZERO_OCTAL_7);
    let checksum: u32 = header.iter().map(|b| u32::from(*b)).sum();
    put(&mut header, 148, &format!("{checksum:06o}\0 "));
    Ok(header)
}

fn parse_octal(field: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field)
        .ok()
        .map(|t| t.trim_matches(|c| c == '\0' || c == ' '))
        .filter(|t| !t.is_empty() && t.bytes().all(|b| (b'0'..=b'7').contains(&b)))
        .context("tar header has a malformed number")?;
    u64::from_str_radix(text, 8).context("tar header number is too large")
}

pub fn archive_entries(meta: &ModuleSetMeta) -> Vec<String> {
    let mut names = vec![META_FILE.to_string()];
    for (partition, data) in &meta.partitions {
        for file in data.module_sha256.keys().chain(data.list_sha256.keys()) {
            names.push(format!("{partition}/{file}"));
        }
    }
    if has_stock_config(meta) {
        names.push(STOCK_CONFIG_FILE.to_string());
    }
    names[1..].sort();
    names
}

fn has_stock_config(meta: &ModuleSetMeta) -> bool {
    meta.stock_kernel
        .as_ref()
        .is_some_and(|stock| stock.config_sha256.is_some())
}

fn expected_hashes(meta: &ModuleSetMeta) -> BTreeMap<String, String> {
    let mut hashes = BTreeMap::new();
    for (partition, data) in &meta.partitions {
        for (file, sha) in data.module_sha256.iter().chain(&data.list_sha256) {
            hashes.insert(format!("{partition}/{file}"), sha.clone());
        }
    }
    if let Some(sha) = meta
        .stock_kernel
        .as_ref()
        .and_then(|stock| stock.config_sha256.as_ref())
    {
        hashes.insert(STOCK_CONFIG_FILE.to_string(), sha.clone());
    }
    hashes
}

pub fn verify_dir(dir: &Path, meta: &ModuleSetMeta) -> Result<usize> {
    let expected = expected_hashes(meta);
    let mut problems = Vec::new();
    let mut found = 0usize;
    for partition in meta.partitions.keys() {
        let root = dir.join(partition);
        let entries =
            fs::read_dir(&root).with_context(|| format!("cannot read {}", root.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = format!("{partition}/{}", entry.file_name().to_string_lossy());
            if !entry.file_type()?.is_file() {
                problems.push(format!("{name} is not a regular file"));
                continue;
            }
            found += 1;
            match expected.get(&name) {
                None => problems.push(format!("{name} is not listed in meta.toml")),
                Some(sha) => {
                    let actual = content::sha256_file(&entry.path())?;
                    if actual != *sha {
                        problems.push(format!("{name} has sha256 {actual}, meta.toml says {sha}"));
                    }
                }
            }
        }
    }
    for name in expected.keys() {
        if !dir.join(name).is_file() {
            problems.push(format!("{name} is listed in meta.toml but missing"));
        }
    }
    if let Some(sha) = expected.get(STOCK_CONFIG_FILE) {
        let path = dir.join(STOCK_CONFIG_FILE);
        if path.is_file() {
            let actual = content::sha256_file(&path)?;
            if actual != *sha {
                problems.push(format!(
                    "{STOCK_CONFIG_FILE} has sha256 {actual}, meta.toml says {sha}"
                ));
            }
        }
    }
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let known = name == META_FILE
            || (name == STOCK_CONFIG_FILE && has_stock_config(meta))
            || meta.partitions.contains_key(&name);
        if !known {
            problems.push(format!("unexpected entry {name} in the module set"));
        }
    }
    if !problems.is_empty() {
        let total = problems.len();
        problems.truncate(8);
        bail!(
            "the module set does not match its meta.toml ({total} problems):\n  {}",
            problems.join("\n  ")
        );
    }
    Ok(found)
}

pub fn pack(home: &Home, name: &str, output: &Path) -> Result<PackOutcome> {
    let meta = moduleset::load(home, name)?;
    let dir = moduleset::module_set_dir(home, name)?;
    verify_dir(&dir, &meta)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.partial-{}",
        output
            .file_name()
            .map_or_else(|| "archive".into(), |n| n.to_string_lossy().into_owned()),
        std::process::id()
    ));
    let result = write_archive(&dir, &meta, &temporary);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = fs::remove_file(&temporary);
            return Err(err);
        }
    };
    fs::rename(&temporary, output)
        .with_context(|| format!("cannot move the archive to {}", output.display()))?;
    Ok(PackOutcome {
        module_set: name.to_string(),
        path: output.to_path_buf(),
        ..outcome
    })
}

fn write_archive(dir: &Path, meta: &ModuleSetMeta, target: &Path) -> Result<PackOutcome> {
    let file =
        fs::File::create(target).with_context(|| format!("cannot create {}", target.display()))?;
    let hashing = HashingWriter {
        inner: io::BufWriter::new(file),
        hasher: Sha256::new(),
        bytes: 0,
    };
    let mut gz = GzBuilder::new()
        .mtime(0)
        .operating_system(GZIP_OS_UNKNOWN)
        .write(hashing, Compression::best());
    let mut files = 0usize;
    let mut raw = 0u64;
    for name in archive_entries(meta) {
        let path = dir.join(&name);
        let size = fs::metadata(&path)
            .with_context(|| format!("cannot read {}", path.display()))?
            .len();
        gz.write_all(&tar_header(&name, size)?)?;
        let mut input =
            fs::File::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
        let copied = io::copy(&mut input, &mut gz)?;
        if copied != size {
            bail!("{} changed while it was being archived", path.display());
        }
        let padding = (BLOCK - (size as usize % BLOCK)) % BLOCK;
        gz.write_all(&vec![0u8; padding])?;
        files += 1;
        raw += size;
    }
    gz.write_all(&[0u8; BLOCK * 2])?;
    let mut hashing = gz.finish()?;
    hashing.flush()?;
    Ok(PackOutcome {
        module_set: String::new(),
        path: target.to_path_buf(),
        sha256: content::hex(&hashing.hasher.finalize()),
        size: hashing.bytes,
        files,
        uncompressed_bytes: raw,
    })
}

fn bad_archive(archive: &Path, reason: impl std::fmt::Display) -> anyhow::Error {
    ConfigError::new(format!(
        "{} is not a valid module set archive: {reason}",
        archive.display()
    ))
    .into()
}

fn safe_entry_name(name: &str) -> Option<(String, String)> {
    if name == META_FILE || name == STOCK_CONFIG_FILE {
        return Some((String::new(), name.to_string()));
    }
    let (partition, file) = name.split_once('/')?;
    let plain =
        !file.is_empty() && file != "." && file != ".." && !file.contains(['/', '\\', '\0']);
    (PARTITIONS.contains(&partition) && plain).then(|| (partition.to_string(), file.to_string()))
}

fn read_exact_or_end(reader: &mut dyn Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        filled += n;
    }
    Ok(true)
}

fn unpack_entries(archive: &Path, staging: &Path, limits: Limits) -> Result<(usize, u64)> {
    let file =
        fs::File::open(archive).with_context(|| format!("cannot open {}", archive.display()))?;
    let mut reader = MultiGzDecoder::new(io::BufReader::new(file));
    let mut header = [0u8; BLOCK];
    let mut entries = 0usize;
    let mut total = 0u64;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        match read_exact_or_end(&mut reader, &mut header) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => return Err(bad_archive(archive, err)),
        }
        if header.iter().all(|b| *b == 0) {
            break;
        }
        entries += 1;
        if entries > MAX_ENTRIES {
            return Err(bad_archive(archive, "too many entries"));
        }
        let stored = parse_octal(&header[148..156]).map_err(|e| bad_archive(archive, e))?;
        let mut check = header;
        check[148..156].fill(b' ');
        if check.iter().map(|b| u64::from(*b)).sum::<u64>() != stored {
            return Err(bad_archive(archive, "a tar header checksum is wrong"));
        }
        if !header[257..262].eq(b"ustar") {
            return Err(bad_archive(archive, "only ustar entries are supported"));
        }
        if header[345..500].iter().any(|b| *b != 0) {
            return Err(bad_archive(archive, "tar name prefixes are not allowed"));
        }
        let kind = header[156];
        if kind != b'0' && kind != 0 {
            return Err(bad_archive(
                archive,
                format!(
                    "entry type {:?} is not allowed (only regular files)",
                    kind as char
                ),
            ));
        }
        let end = header[..NAME_FIELD]
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(NAME_FIELD);
        let name = String::from_utf8_lossy(&header[..end]).into_owned();
        let Some((partition, file_name)) = safe_entry_name(&name) else {
            return Err(bad_archive(
                archive,
                format!("entry name {name:?} is not allowed"),
            ));
        };
        if !seen.insert(name.clone()) {
            return Err(bad_archive(archive, format!("{name} appears twice")));
        }
        let size = parse_octal(&header[124..136]).map_err(|e| bad_archive(archive, e))?;
        if size > limits.max_entry_bytes {
            return Err(bad_archive(
                archive,
                format!("{name} is larger than {} bytes", limits.max_entry_bytes),
            ));
        }
        total += size;
        if total > limits.max_total_bytes {
            return Err(bad_archive(
                archive,
                format!(
                    "the content is larger than {} bytes",
                    limits.max_total_bytes
                ),
            ));
        }
        let target_dir = if partition.is_empty() {
            staging.to_path_buf()
        } else {
            staging.join(&partition)
        };
        fs::create_dir_all(&target_dir)
            .with_context(|| format!("cannot create {}", target_dir.display()))?;
        let target = target_dir.join(&file_name);
        let mut out = fs::File::create(&target)
            .with_context(|| format!("cannot create {}", target.display()))?;
        let copied = io::copy(&mut (&mut reader).take(size), &mut out)
            .map_err(|e| bad_archive(archive, e))?;
        if copied != size {
            return Err(bad_archive(archive, format!("{name} is truncated")));
        }
        let padding = (BLOCK - (size as usize % BLOCK)) % BLOCK;
        let mut skip = [0u8; BLOCK];
        reader
            .read_exact(&mut skip[..padding])
            .map_err(|e| bad_archive(archive, e))?;
    }
    if entries == 0 {
        return Err(bad_archive(archive, "it is empty"));
    }
    Ok((entries, total))
}

pub fn import(
    home: &Home,
    archive: &Path,
    expected_sha256: Option<&str>,
    force: bool,
) -> Result<ImportOutcome> {
    import_with(home, archive, expected_sha256, force, Limits::default())
}

pub fn import_with(
    home: &Home,
    archive: &Path,
    expected_sha256: Option<&str>,
    force: bool,
    limits: Limits,
) -> Result<ImportOutcome> {
    import_checked(home, archive, expected_sha256, force, limits, &|_| Ok(()))
}

/// [`import_with`] that runs `accept` on the staged module set's
/// `meta.toml` after its files are verified and before anything installed
/// is touched: an `Err` of `accept` leaves `LUNAR_HOME/modules/` as it was.
pub fn import_checked(
    home: &Home,
    archive: &Path,
    expected_sha256: Option<&str>,
    force: bool,
    limits: Limits,
    accept: &dyn Fn(&ModuleSetMeta) -> Result<()>,
) -> Result<ImportOutcome> {
    let archive_sha256 = content::sha256_file(archive)?;
    if let Some(expected) = expected_sha256
        && !expected.eq_ignore_ascii_case(&archive_sha256)
    {
        return Err(ConfigError::new(format!(
            "{} has sha256 {archive_sha256}, expected {expected}",
            archive.display()
        ))
        .into());
    }
    let staging = home.join(format!("{STAGING_DIR}-{}", std::process::id()))?;
    home::remove_tree(&staging)?;
    fs::create_dir_all(&staging).with_context(|| format!("cannot create {}", staging.display()))?;
    let result = import_into(home, archive, &staging, force, limits, accept);
    let _ = home::remove_tree(&staging);
    let (module_set, dir, files, bytes) = result?;
    Ok(ImportOutcome {
        module_set,
        dir,
        archive_sha256,
        files,
        bytes,
    })
}

fn import_into(
    home: &Home,
    archive: &Path,
    staging: &Path,
    force: bool,
    limits: Limits,
    accept: &dyn Fn(&ModuleSetMeta) -> Result<()>,
) -> Result<(String, PathBuf, usize, u64)> {
    let (entries, bytes) = unpack_entries(archive, staging, limits)?;
    let text = fs::read_to_string(staging.join(META_FILE))
        .map_err(|_| bad_archive(archive, "it has no meta.toml"))?;
    let meta =
        ModuleSetMeta::from_toml(&text).map_err(|e| bad_archive(archive, format!("{e:#}")))?;
    if let Some(unknown) = meta
        .partitions
        .keys()
        .find(|p| !PARTITIONS.contains(&p.as_str()))
    {
        return Err(bad_archive(
            archive,
            format!("meta.toml has an unknown partition {unknown}"),
        ));
    }
    let target = moduleset::module_set_dir(home, &meta.name)?;
    if target.exists() && !force {
        return Err(ConfigError::new(format!(
            "module set {} already exists at {}; pass --force to replace it",
            meta.name,
            target.display()
        ))
        .into());
    }
    verify_dir(staging, &meta).map_err(|e| bad_archive(archive, format!("{e:#}")))?;
    accept(&meta)?;
    let modules = home.join(MODULES_DIR)?;
    fs::create_dir_all(&modules).with_context(|| format!("cannot create {}", modules.display()))?;
    home::remove_tree(&target)?;
    fs::rename(staging, &target)
        .with_context(|| format!("cannot move {} to {}", staging.display(), target.display()))?;
    Ok((meta.name, target, entries, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Flavor;
    use crate::device::moduleset::{ExtractRequest, extract};
    use crate::infra::runner::Runner;

    fn scratch(name: &str) -> (Home, PathBuf) {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/modarchive")
            .join(name);
        let _ = home::remove_tree(&dir);
        fs::create_dir_all(&dir).unwrap();
        (Home::new(dir.join("home")), dir)
    }

    fn write(path: &Path, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn no_runner() -> Result<Runner> {
        bail!("no runner needed")
    }

    fn module_set(home: &Home, root: &Path, name: &str) {
        write(&root.join("in/vendor_boot/a.ko"), &vec![b'A'; 700]);
        write(&root.join("in/vendor_boot/modules.load"), b"a.ko\n");
        write(&root.join("in/vendor_dlkm/b.ko"), b"BBB");
        write(&root.join("in/system_dlkm/c.ko"), &[]);
        let inputs = vec![root.join("in").display().to_string()];
        extract(
            home,
            &ExtractRequest {
                inputs: &inputs,
                name,
                device: Some("aurora"),
                firmware: Some("OS3"),
                flavor: Flavor::Gki,
                system_dlkm_release: None,
                force: false,
                ota: None,
                identity: None,
                absent: &[],
            },
            &mut no_runner,
        )
        .unwrap();
    }

    fn raw_tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, kind, data) in entries {
            let mut header = tar_header(name, data.len() as u64).unwrap();
            header[156] = *kind;
            header[148..156].fill(b' ');
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend(header);
            tar.extend(*data);
            tar.resize(tar.len().div_ceil(BLOCK) * BLOCK, 0);
        }
        tar.extend([0u8; BLOCK * 2]);
        tar
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = GzBuilder::new().write(Vec::new(), Compression::fast());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    fn reasons(err: &anyhow::Error) -> String {
        format!("{err:#}")
    }

    fn archive_names(path: &Path) -> Vec<String> {
        let mut tar = Vec::new();
        MultiGzDecoder::new(fs::File::open(path).unwrap())
            .read_to_end(&mut tar)
            .unwrap();
        let mut names = Vec::new();
        let mut pos = 0;
        while tar[pos..pos + BLOCK].iter().any(|b| *b != 0) {
            let header = &tar[pos..pos + BLOCK];
            let end = header[..NAME_FIELD].iter().position(|b| *b == 0).unwrap();
            names.push(String::from_utf8_lossy(&header[..end]).into_owned());
            assert_eq!(&header[100..107], b"0000644");
            assert_eq!(&header[108..115], b"0000000");
            assert_eq!(&header[136..147], b"00000000000");
            assert_eq!(&header[265..329], &[0u8; 64]);
            let size = parse_octal(&header[124..136]).unwrap() as usize;
            pos += BLOCK + size.div_ceil(BLOCK) * BLOCK;
        }
        names
    }

    #[test]
    fn packing_is_reproducible_and_sorted() {
        let (home, root) = scratch("pack");
        module_set(&home, &root, "demo");
        let first = pack(&home, "demo", &root.join("one.tar.gz")).unwrap();
        let second = pack(&home, "demo", &root.join("sub/two.tar.gz")).unwrap();
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(
            fs::read(&first.path).unwrap(),
            fs::read(&second.path).unwrap()
        );
        assert_eq!(first.size, fs::metadata(&first.path).unwrap().len());
        assert_eq!(first.sha256, content::sha256_file(&first.path).unwrap());
        assert_eq!(first.files, 5);
        assert_eq!(
            first.uncompressed_bytes,
            700 + 5
                + 3
                + fs::metadata(root.join("home/modules/demo/meta.toml"))
                    .unwrap()
                    .len()
        );
        assert_eq!(
            archive_names(&first.path),
            [
                "meta.toml",
                "system_dlkm/c.ko",
                "vendor_boot/a.ko",
                "vendor_boot/modules.load",
                "vendor_dlkm/b.ko"
            ]
        );
        assert_eq!(
            &fs::read(&first.path).unwrap()[..10],
            &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 255]
        );
        assert!(!root.join(".one.tar.gz.partial-1").exists());
    }

    #[test]
    fn the_stock_config_travels_with_the_module_set() {
        use sha2::Digest;
        let (home, root) = scratch("stock");
        module_set(&home, &root, "demo");
        let plain = pack(&home, "demo", &root.join("plain.tar.gz")).unwrap();
        let dir = root.join("home/modules/demo");
        let config = "CONFIG_A=y\n# CONFIG_B is not set\n";
        fs::write(dir.join(STOCK_CONFIG_FILE), config).unwrap();
        let mut meta = moduleset::load(&home, "demo").unwrap();
        meta.stock_kernel = Some(moduleset::StockKernelMeta {
            banner: Some("Linux version 6.1.1".to_string()),
            config_options: Some(2),
            config_sha256: Some(content::hex(&Sha256::digest(config.as_bytes()))),
        });
        fs::write(dir.join(META_FILE), meta.to_toml().unwrap()).unwrap();
        let packed = pack(&home, "demo", &root.join("stock.tar.gz")).unwrap();
        assert_eq!(packed.files, plain.files + 1);
        assert!(archive_entries(&meta).contains(&STOCK_CONFIG_FILE.to_string()));

        let other = Home::new(root.join("other-home"));
        let imported = import(&other, &packed.path, None, false).unwrap();
        assert_eq!(
            fs::read_to_string(imported.dir.join(STOCK_CONFIG_FILE)).unwrap(),
            config
        );
        assert_eq!(moduleset::load(&other, "demo").unwrap(), meta);

        fs::write(imported.dir.join(STOCK_CONFIG_FILE), "CONFIG_A=n\n").unwrap();
        let err = verify_dir(&imported.dir, &meta).unwrap_err();
        assert!(err.to_string().contains(STOCK_CONFIG_FILE), "{err}");
        fs::remove_file(imported.dir.join(STOCK_CONFIG_FILE)).unwrap();
        let err = verify_dir(&imported.dir, &meta).unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");

        let mut without = meta.clone();
        without.stock_kernel = None;
        fs::write(imported.dir.join(STOCK_CONFIG_FILE), config).unwrap();
        let err = verify_dir(&imported.dir, &without).unwrap_err();
        assert!(err.to_string().contains("unexpected entry"), "{err}");
    }

    #[test]
    fn the_qemu_skip_list_travels_with_the_module_set() {
        let (home, root) = scratch("qskip");
        module_set(&home, &root, "demo");
        let mut meta = moduleset::load(&home, "demo").unwrap();
        meta.add_qemu_skip("a", "reads AMU counters").unwrap();
        moduleset::save_meta(&home, &meta).unwrap();
        let first = pack(&home, "demo", &root.join("one.tar.gz")).unwrap();
        let second = pack(&home, "demo", &root.join("two.tar.gz")).unwrap();
        assert_eq!(first.sha256, second.sha256);

        let other = Home::new(root.join("other-home"));
        let imported = import(&other, &first.path, Some(&first.sha256), false).unwrap();
        let loaded = moduleset::load(&other, "demo").unwrap();
        assert_eq!(loaded.qemu_skip, meta.qemu_skip);
        assert_eq!(
            fs::read(imported.dir.join(META_FILE)).unwrap(),
            fs::read(root.join("home/modules/demo").join(META_FILE)).unwrap()
        );
        let repacked = pack(&other, "demo", &root.join("again.tar.gz")).unwrap();
        assert_eq!(repacked.sha256, first.sha256);
    }

    #[test]
    fn pack_and_import_round_trip() {
        let (home, root) = scratch("roundtrip");
        module_set(&home, &root, "demo");
        let packed = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap();

        let other = Home::new(root.join("other-home"));
        let imported = import(&other, &packed.path, Some(&packed.sha256), false).unwrap();
        assert_eq!(imported.module_set, "demo");
        assert_eq!(imported.files, 5);
        assert_eq!(imported.archive_sha256, packed.sha256);
        let meta = moduleset::load(&other, "demo").unwrap();
        assert_eq!(meta, moduleset::load(&home, "demo").unwrap());
        for name in archive_entries(&meta) {
            assert_eq!(
                fs::read(imported.dir.join(&name)).unwrap(),
                fs::read(root.join("home/modules/demo").join(&name)).unwrap(),
                "{name}"
            );
        }
        assert!(!other.root().join("tmp").read_dir().unwrap().any(|_| true));

        let err = import(&other, &packed.path, None, false).unwrap_err();
        assert!(err.is::<ConfigError>() && reasons(&err).contains("--force"));
        import(&other, &packed.path, None, true).unwrap();
        let repacked = pack(&other, "demo", &root.join("again.tar.gz")).unwrap();
        assert_eq!(repacked.sha256, packed.sha256);
    }

    #[test]
    fn a_wrong_checksum_creates_nothing() {
        let (home, root) = scratch("checksum");
        module_set(&home, &root, "demo");
        let packed = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap();
        let other = Home::new(root.join("other-home"));
        let err = import(&other, &packed.path, Some(&"0".repeat(64)), false).unwrap_err();
        assert!(reasons(&err).contains("expected 0000"), "{}", reasons(&err));
        assert!(!other.root().join("modules").exists());
        let upper = packed.sha256.to_uppercase();
        import(&other, &packed.path, Some(&upper), false).unwrap();
    }

    #[test]
    fn damaged_archives_are_rejected_and_cleaned_up() {
        let (home, root) = scratch("damaged");
        module_set(&home, &root, "demo");
        let packed = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap();
        let bytes = fs::read(&packed.path).unwrap();
        let other = Home::new(root.join("other-home"));
        let check = |name: &str, data: &[u8], needle: &str| {
            let path = root.join(name);
            fs::write(&path, data).unwrap();
            let err = import(&other, &path, None, false).unwrap_err();
            assert!(reasons(&err).contains(needle), "{name}: {}", reasons(&err));
            assert!(!other.root().join("modules/demo").exists(), "{name}");
            let left = other.root().join("tmp");
            assert!(
                !left.exists() || left.read_dir().unwrap().next().is_none(),
                "{name}"
            );
        };
        let mut flipped = bytes.clone();
        flipped[bytes.len() / 2] ^= 0xff;
        check("flipped.tar.gz", &flipped, "not a valid module set archive");
        check(
            "truncated.tar.gz",
            &bytes[..bytes.len() / 2],
            "not a valid module set archive",
        );
        check(
            "garbage.tar.gz",
            b"hello world",
            "not a valid module set archive",
        );

        let mut tar = Vec::new();
        MultiGzDecoder::new(&bytes[..])
            .read_to_end(&mut tar)
            .unwrap();
        let at = tar
            .windows(700)
            .position(|w| w.iter().all(|b| *b == b'A'))
            .unwrap();
        tar[at] = b'Z';
        check(
            "tampered.tar.gz",
            &gzip(&tar),
            "vendor_boot/a.ko has sha256",
        );
        check("empty.tar.gz", &gzip(&[0u8; 1024]), "it is empty");
        check(
            "nometa.tar.gz",
            &gzip(&raw_tar(&[("vendor_boot/a.ko", b'0', b"x")])),
            "no meta.toml",
        );
    }

    #[test]
    fn unsafe_entries_are_refused() {
        let (home, root) = scratch("unsafe");
        module_set(&home, &root, "demo");
        let other = Home::new(root.join("other-home"));
        for (label, entry) in [
            ("parent", ("../evil.ko", b'0')),
            ("nested parent", ("vendor_boot/../x.ko", b'0')),
            ("absolute", ("/etc/passwd", b'0')),
            ("nested", ("vendor_boot/sub/a.ko", b'0')),
            ("unknown partition", ("modem/a.ko", b'0')),
            ("symlink", ("vendor_boot/a.ko", b'2')),
            ("hard link", ("vendor_boot/a.ko", b'1')),
            ("directory", ("vendor_boot/", b'5')),
            ("dot", ("vendor_boot/.", b'0')),
            ("backslash", ("vendor_boot\\a.ko", b'0')),
            ("pax header", ("vendor_boot/a.ko", b'x')),
        ] {
            let path = root.join("evil.tar.gz");
            fs::write(&path, gzip(&raw_tar(&[(entry.0, entry.1, b"x")]))).unwrap();
            let err = import(&other, &path, None, false).unwrap_err();
            assert!(
                reasons(&err).contains("not a valid module set archive"),
                "{label}: {}",
                reasons(&err)
            );
        }
        assert!(!root.join("evil.ko").exists() && !other.root().join("modules").exists());
        let twice = gzip(&raw_tar(&[
            ("meta.toml", b'0', b"a"),
            ("meta.toml", b'0', b"b"),
        ]));
        let path = root.join("twice.tar.gz");
        fs::write(&path, twice).unwrap();
        assert!(reasons(&import(&other, &path, None, false).unwrap_err()).contains("twice"));
    }

    #[test]
    fn size_limits_are_enforced() {
        let (home, root) = scratch("limits");
        module_set(&home, &root, "demo");
        let packed = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap();
        let other = Home::new(root.join("other-home"));
        let small_entry = Limits {
            max_entry_bytes: 600,
            max_total_bytes: 1 << 20,
        };
        let err = import_with(&other, &packed.path, None, false, small_entry).unwrap_err();
        assert!(
            reasons(&err).contains("is larger than 600 bytes"),
            "{}",
            reasons(&err)
        );
        let small_total = Limits {
            max_entry_bytes: 1 << 20,
            max_total_bytes: 800,
        };
        let err = import_with(&other, &packed.path, None, false, small_total).unwrap_err();
        assert!(
            reasons(&err).contains("the content is larger than 800 bytes"),
            "{}",
            reasons(&err)
        );
        assert!(!other.root().join("modules/demo").exists());
    }

    #[test]
    fn packing_a_modified_module_set_is_refused() {
        let (home, root) = scratch("modified");
        module_set(&home, &root, "demo");
        fs::write(root.join("home/modules/demo/vendor_dlkm/b.ko"), b"changed").unwrap();
        let err = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap_err();
        assert!(
            reasons(&err).contains("vendor_dlkm/b.ko has sha256"),
            "{}",
            reasons(&err)
        );
        assert!(!root.join("demo.tar.gz").exists());
        fs::write(root.join("home/modules/demo/vendor_dlkm/b.ko"), b"BBB").unwrap();
        write(&root.join("home/modules/demo/vendor_dlkm/extra.ko"), b"x");
        let err = pack(&home, "demo", &root.join("demo.tar.gz")).unwrap_err();
        assert!(
            reasons(&err).contains("is not listed in meta.toml"),
            "{}",
            reasons(&err)
        );
        assert!(pack(&home, "missing", &root.join("x.tar.gz")).is_err());
    }
}
