// SPDX-License-Identifier: Apache-2.0
//! The core's side of the embed stage: what lunar does with the members of
//! the module groups it built before an embed plugin sees anything.
//!
//! - [`capture`]: each product of the DDK build is read once, below the
//!   core-created group work directory and without following a link, as a
//!   regular file; every later step uses those bytes.
//! - [`sign`]: the captured bytes are written once into a fresh
//!   `out/lunar-embed/`, stripped of debug info, signed with the build's
//!   key, checked (signature marker, N1 names, N7 vermagic) and compressed
//!   with zstd. Nothing else is ever signed here: the input is only what
//!   [`capture`] returned.
//! - [`facts`]: the parsed facts of the kernel, the groups and the module
//!   sets that the consumer's embed plugin checks (`facts.json`).
//! - [`check_image`]: after the second Image pass, every blob's zstd frame
//!   must occur in the final raw Image.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use lunar_plugin_api::{HookBuild, HookGroup};
use object::{Object, ObjectSection};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::build::index::VendorIndex;
use crate::build::kconfig;
use crate::build::modgroup::ddk::Computed;
use crate::build::modgroup::{BuiltGroup, GroupJob};
use crate::config::device::ResolvedDevice;
use crate::config::module_groups::ResolvedGroup;
use crate::device::modules;
use crate::device::moduleset;
use crate::device::moduleset::Partition;
use crate::device::verify::{self, LoadedSet};
use crate::infra::error::ConfigError;
use crate::infra::home::Home;
use crate::kmi::modcheck::{self, ModuleInfo};
use crate::plugin::Origin;
use crate::plugin::embed::SignedModule;
use crate::plugin::hook::EmbedHooks;
use crate::plugin::keys::CheckedKeys;
use crate::plugin::tree;
use crate::source::content;

/// Where the members are signed and compressed, under the output directory.
pub const WORK_DIR: &str = "lunar-embed";
/// The largest DDK product lunar reads. Products still carry their debug
/// information: the 6.1 WLAN driver alone is over 500 MiB before the strip.
pub const PRODUCT_LIMIT: u64 = 2 << 30;
const _: () = assert!(
    PRODUCT_LIMIT >= 1 << 30,
    "unstripped modules exceed 512 MiB"
);
/// The partitions of a module set that are searched for stock images.
pub const STOCK_PARTITIONS: [Partition; 3] = [
    Partition::VendorBoot,
    Partition::VendorDlkm,
    Partition::SystemDlkm,
];
/// The version of `facts.json`.
pub const FACTS_SCHEMA_VERSION: u32 = 1;

/// `struct module_signature`: algo, hash, id_type, signer_len, key_id_len,
/// __pad[3], __be32 sig_len.
const SIGNATURE_INFO_LEN: usize = 12;
const PKEY_ID_PKCS7: u8 = 2;
const THIS_MODULE_SECTION: &str = ".gnu.linkonce.this_module";
/// Offset of `name` in `struct module` on 64-bit 6.1: `enum module_state
/// state` (4 bytes, padded to 8) and `struct list_head list` (16) come first.
const THIS_MODULE_NAME_OFFSET: usize = 24;
/// MODULE_NAME_LEN on 64-bit: 64 - sizeof(unsigned long).
const MODULE_NAME_LEN: usize = 56;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The image without its module signature, cut like `module_sig_check()`
/// and `mod_check_sig()` of 6.1 do for an unmangled load. An image without
/// the marker is returned unchanged; a marker with a malformed signature
/// block is an error. That is stricter than the kernel: mod_check_sig()
/// returns -EBADMSG or -ENOPKG, and GKI (signatures not enforced) still
/// loads the module on -ENOPKG, but such an image is no stock image we can
/// vouch for.
pub fn strip_signature(data: &[u8]) -> Result<&[u8]> {
    let marker = modcheck::SIGNATURE_MARKER;
    if data.len() <= marker.len() || !data.ends_with(marker) {
        return Ok(data);
    }
    let len = data.len() - marker.len();
    if len <= SIGNATURE_INFO_LEN {
        bail!("the module signature is truncated");
    }
    let info = &data[len - SIGNATURE_INFO_LEN..len];
    let sig_len = u32::from_be_bytes(info[8..12].try_into().expect("4 bytes")) as usize;
    if sig_len >= len - SIGNATURE_INFO_LEN {
        bail!("the module signature claims {sig_len} bytes, more than the file holds");
    }
    if info[2] != PKEY_ID_PKCS7 {
        bail!(
            "the module signature has id_type {}, not PKCS#7 ({PKEY_ID_PKCS7})",
            info[2]
        );
    }
    if info[..2] != [0, 0] || info[3..8] != [0; 5] {
        bail!("the module signature has nonzero algo, hash, signer, key id or padding bytes");
    }
    Ok(&data[..len - SIGNATURE_INFO_LEN - sig_len])
}

fn config_enabled(config: &BTreeMap<String, Option<String>>, symbol: &str) -> bool {
    matches!(config.get(symbol), Some(Some(value)) if value == "y")
}

/// The part of the vermagic after the kernel release, as 6.1
/// `include/linux/vermagic.h` builds it from `.config`. With
/// CONFIG_MODVERSIONS, `same_magic()` compares only this part.
pub fn vermagic_tail(config_text: &str, arch: &str) -> Result<String> {
    let config = kconfig::parse_config(config_text);
    let on = |symbol: &str| config_enabled(&config, symbol);
    if on("CONFIG_RANDSTRUCT") {
        bail!("CONFIG_RANDSTRUCT adds a seed to the vermagic; module groups do not support it");
    }
    let arch_magic = match arch {
        "arm64" => "aarch64",
        other => bail!("module groups do not know the vermagic of architecture {other}"),
    };
    let mut tail = String::new();
    if on("CONFIG_SMP") {
        tail.push_str("SMP ");
    }
    if on("CONFIG_PREEMPT_BUILD") {
        tail.push_str("preempt ");
    } else if on("CONFIG_PREEMPT_RT") {
        tail.push_str("preempt_rt ");
    }
    if on("CONFIG_MODULE_UNLOAD") {
        tail.push_str("mod_unload ");
    }
    if on("CONFIG_MODVERSIONS") {
        tail.push_str("modversions ");
    }
    tail.push_str(arch_magic);
    Ok(tail)
}

/// The hash `sign-file` must use: CONFIG_MODULE_SIG_HASH, the algorithm the
/// kernel signs its own modules with (sha1 on android14-6.1 GKI; the
/// BoringSSL that build-tools ships signs nothing else).
pub fn sig_hash(config_text: &str) -> Result<String> {
    let config = kconfig::parse_config(config_text);
    let hash = match config.get("CONFIG_MODULE_SIG_HASH") {
        Some(Some(value)) => value.trim_matches('"').to_string(),
        _ => bail!("CONFIG_MODULE_SIG_HASH is not set; cannot sign modules"),
    };
    if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("CONFIG_MODULE_SIG_HASH {hash:?} is not a hash name");
    }
    Ok(hash)
}

/// The name in `.gnu.linkonce.this_module` (`struct module`'s `name`).
pub fn this_module_name(image: &[u8]) -> Result<String> {
    let file = object::File::parse(image).context("not a readable ELF object")?;
    let section = file
        .section_by_name(THIS_MODULE_SECTION)
        .with_context(|| format!("no {THIS_MODULE_SECTION} section"))?;
    let data = section
        .data()
        .with_context(|| format!("cannot read {THIS_MODULE_SECTION}"))?;
    let field = data
        .get(THIS_MODULE_NAME_OFFSET..THIS_MODULE_NAME_OFFSET + MODULE_NAME_LEN)
        .with_context(|| format!("{THIS_MODULE_SECTION} is too short"))?;
    let end = field
        .iter()
        .position(|b| *b == 0)
        .with_context(|| format!("the name in {THIS_MODULE_SECTION} is not terminated"))?;
    Ok(String::from_utf8_lossy(&field[..end]).into_owned())
}

/// N1 for one image: the name in `.gnu.linkonce.this_module` and modinfo
/// `name` both equal the member name. `what` says which image it is.
pub fn check_names(member: &str, image: &[u8], what: &str) -> Vec<String> {
    let mut problems = Vec::new();
    match this_module_name(image) {
        Ok(name) if name == member => {}
        Ok(name) => problems.push(format!(
            "N1: {what} of member {member} is named {name:?} in {THIS_MODULE_SECTION}"
        )),
        Err(err) => problems.push(format!("N1: {what} of member {member}: {err:#}")),
    }
    let modinfo = match modcheck::parse_module(image) {
        Ok(info) => info.modinfo_value("name").map(str::to_string),
        Err(err) => {
            problems.push(format!("N1: {what} of member {member}: {err:#}"));
            return problems;
        }
    };
    match modinfo {
        Some(name) if name == member => {}
        Some(name) => problems.push(format!(
            "N1: {what} of member {member} has modinfo name {name:?}"
        )),
        None => problems.push(format!("N1: {what} of member {member} has no modinfo name")),
    }
    problems
}

/// N7: the vermagic of a replacement after its first space equals the
/// tail this kernel's `.config` gives.
pub fn check_vermagic(member: &str, image: &[u8], tail: &str) -> Option<String> {
    let vermagic = modcheck::parse_module(image)
        .ok()
        .and_then(|info| info.modinfo_value("vermagic").map(str::to_string));
    let Some(vermagic) = vermagic else {
        return Some(format!("N7: the replacement of {member} has no vermagic"));
    };
    let found = vermagic.split_once(' ').map_or("", |(_, rest)| rest);
    (found != tail).then(|| {
        format!("N7: the replacement of {member} has vermagic {vermagic:?}; this kernel expects \"<release> {tail}\"")
    })
}

/// The stock files of `member` in a module set: every `<name>.ko` (with
/// `-` or `_`) in the searched partitions, in partition order, sorted.
pub fn stock_files(set_dir: &Path, member: &str) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for partition in STOCK_PARTITIONS {
        let dir = set_dir.join(partition.as_str());
        if !dir.is_dir() {
            continue;
        }
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("cannot read {}", dir.display()))?
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                name.ends_with(modules::MODULE_SUFFIX)
                    && modules::module_name(&name) == member
                    && path.is_file()
            })
            .collect();
        entries.sort();
        found.extend(entries);
    }
    Ok(found)
}

fn sha256_hex(bytes: &[u8]) -> String {
    content::hex(&Sha256::digest(bytes))
}

/// Reads the product `relative` (`<package>/<name>.ko`) of a DDK build
/// below the group's work directory `work`, which lunar created: every
/// part of `relative` is opened without following a link, and only a
/// regular file is read, once. A link or anything but a regular file is
/// an error; nothing is signed then.
pub fn capture(work: &Path, relative: &str) -> Result<Vec<u8>> {
    tree::read_below(work, Path::new(relative), PRODUCT_LIMIT).with_context(|| {
        format!(
            "cannot read the module {relative} that the build of the group wrote in {} (lunar reads only a regular file there, never through a link)",
            work.display()
        )
    })
}

/// A member of a module group as the DDK build wrote it, captured once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    /// The indexed directory ID of its group.
    pub group: String,
    pub name: String,
    /// The bytes [`capture`] read.
    pub raw: Vec<u8>,
}

/// What [`sign`] needs besides the products: where to write them, the
/// tools as the runner sees them, and how to run a tool.
pub struct Signing<'a> {
    /// `out/lunar-embed` on the host; lunar removes and creates it.
    pub host_dir: &'a Path,
    /// The same directory as the runner sees it.
    pub view_dir: &'a Path,
    /// `scripts/sign-file`, the key and the certificate as the runner sees
    /// them.
    pub sign_file: &'a str,
    pub pem: &'a str,
    pub x509: &'a str,
    /// The final `.config` (signing hash and vermagic tail).
    pub config: &'a str,
    pub arch: &'a str,
    /// Runs a tool: a log name and the arguments.
    pub run: &'a mut dyn FnMut(&str, Vec<String>) -> Result<()>,
}

/// Signs and compresses `products`, each from its captured bytes only: the
/// bytes (any old signature cut off) are written once into a fresh
/// [`WORK_DIR`], stripped of debug info and signed with the build's key;
/// the signed file must carry the signature marker and pass N1 and N7.
/// Every problem of every member is listed ("N module checks failed").
/// Then each is compressed with `zstd -19 --no-check`, and the blob must
/// decompress to exactly the signed bytes those checks read (and the
/// record hashes): the blob carries nothing but them.
pub fn sign(products: &[Product], signing: &mut Signing) -> Result<Vec<SignedModule>> {
    let hash = sig_hash(signing.config)?;
    let tail = vermagic_tail(signing.config, signing.arch)?;
    let host = signing.host_dir;
    match fs::symlink_metadata(host) {
        Ok(_) => {
            fs::remove_dir_all(host).with_context(|| format!("cannot remove {}", host.display()))?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", host.display())),
    }
    fs::create_dir_all(host).with_context(|| format!("cannot create {}", host.display()))?;
    let dir = tree::open_dir(host).with_context(|| format!("cannot open {}", host.display()))?;
    let mut problems = Vec::new();
    let mut signed = Vec::new();
    for product in products {
        let name = &product.name;
        let file = format!("{name}{}", modules::MODULE_SUFFIX);
        let image = strip_signature(&product.raw)
            .with_context(|| format!("module group {}: member {name}", product.group))?;
        {
            use std::io::Write as _;
            let mut out = tree::create_new_at(&dir, std::ffi::OsStr::new(&file), 0o644)
                .with_context(|| format!("cannot create {} in {}", file, host.display()))?;
            out.write_all(image)
                .with_context(|| format!("cannot write {}", host.join(&file).display()))?;
        }
        let view_ko = signing.view_dir.join(&file).display().to_string();
        (signing.run)(
            &format!("embed-strip-{name}"),
            vec![
                "llvm-strip".to_string(),
                "--strip-debug".to_string(),
                view_ko.clone(),
            ],
        )?;
        (signing.run)(
            &format!("embed-sign-{name}"),
            vec![
                signing.sign_file.to_string(),
                hash.clone(),
                signing.pem.to_string(),
                signing.x509.to_string(),
                view_ko,
            ],
        )?;
        let data = tree::read_below(host, Path::new(&file), PRODUCT_LIMIT)
            .with_context(|| format!("cannot read the signed {}", host.join(&file).display()))?;
        if !modcheck::has_signature(&data) {
            problems.push(format!(
                "member {name} of {} has no signature after signing",
                product.group
            ));
            continue;
        }
        problems.extend(check_names(name, &data, "the replacement"));
        problems.extend(check_vermagic(name, &data, &tail));
        signed.push((product, data));
    }
    if !problems.is_empty() {
        bail!(
            "{} module checks failed:\n  {}",
            problems.len(),
            problems.join("\n  ")
        );
    }
    let mut out = Vec::new();
    for (product, data) in signed {
        let name = &product.name;
        let ko = format!("{name}{}", modules::MODULE_SUFFIX);
        let zst = format!("{name}{}", crate::plugin::embed::BLOB_SUFFIX);
        (signing.run)(
            &format!("embed-zstd-{name}"),
            vec![
                "zstd".to_string(),
                "-19".to_string(),
                "--no-check".to_string(),
                "-q".to_string(),
                "-f".to_string(),
                signing.view_dir.join(&ko).display().to_string(),
                "-o".to_string(),
                signing.view_dir.join(&zst).display().to_string(),
            ],
        )?;
        let zst_file = zst;
        let zst = tree::read_below(host, Path::new(&zst_file), PRODUCT_LIMIT)
            .with_context(|| format!("cannot read {}", host.join(&zst_file).display()))?;
        if unzstd(&zst).with_context(|| format!("cannot decompress {zst_file}"))? != data {
            bail!(
                "{zst_file} does not decompress to the signed {ko} that lunar checked; nothing is embedded"
            );
        }
        out.push(SignedModule {
            name: name.clone(),
            group: product.group.clone(),
            raw_sha256: sha256_hex(&product.raw),
            sha256: sha256_hex(&data),
            size: data.len() as u64,
            zst,
        });
    }
    Ok(out)
}

/// The bytes of the single zstd frame `zst`, at most [`PRODUCT_LIMIT`];
/// anything after the frame is an error.
fn unzstd(zst: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut rest = zst;
    let mut out = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(&mut rest)
        .map_err(|err| anyhow::anyhow!("not a zstd frame: {err}"))?
        .take(PRODUCT_LIMIT + 1)
        .read_to_end(&mut out)
        .context("not a valid zstd frame")?;
    if out.len() as u64 > PRODUCT_LIMIT {
        bail!("it expands to more than {PRODUCT_LIMIT} bytes");
    }
    if !rest.is_empty() {
        bail!("{} bytes follow its zstd frame", rest.len());
    }
    Ok(out)
}

/// `Err` unless every blob's whole zstd frame occurs somewhere in the
/// final raw `Image` (presence only).
pub fn check_image(image: &[u8], blobs: &[(&str, &[u8])]) -> Result<()> {
    let missing: Vec<String> = blobs
        .iter()
        .filter(|(_, zst)| !contains(image, zst))
        .map(|(name, _)| format!("the blob of {name} is not in the final Image"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    bail!(
        "{} embedded modules are missing from the Image of the second pass:\n  {}",
        missing.len(),
        missing.join("\n  ")
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return false;
    }
    let first = &needle[..needle.len().min(ZSTD_MAGIC.len())];
    haystack
        .windows(first.len())
        .enumerate()
        .filter(|(_, window)| *window == first)
        .any(|(at, _)| haystack[at..].starts_with(needle))
}

/// A group as `facts.json` describes it.
pub struct GroupFacts<'a> {
    /// The indexed directory ID.
    pub id: &'a str,
    /// `id` of its group.toml.
    pub name: &'a str,
    /// The captured members (name, raw bytes), in build order.
    pub members: &'a [(String, Vec<u8>)],
    pub computed: &'a Computed,
    /// The msm `Module.symvers`, symbol to CRC.
    pub msm: &'a BTreeMap<String, String>,
}

/// A module set as `facts.json` describes it: its name in `build.sets`,
/// its directory and what [`verify::read_set`] read of it.
pub struct SetFacts<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
    pub loaded: &'a LoadedSet,
}

/// What `facts.json` is made of.
pub struct FactsInput<'a> {
    /// `vmlinux.symvers` rows of vmlinux, symbol to normalized CRC.
    pub vmlinux: &'a BTreeMap<String, String>,
    /// `modules.builtin` of the first pass (empty when missing).
    pub builtin: &'a str,
    /// The modules of module features, (file name, parsed), in build order.
    pub built: &'a [(String, ModuleInfo)],
    /// `expect.modules_not_loaded.names`.
    pub not_loaded: &'a [String],
    pub groups: &'a [GroupFacts<'a>],
    /// In `build.sets` order.
    pub sets: &'a [SetFacts<'a>],
}

fn pairs<T: Clone + serde::Serialize>(map: &BTreeMap<String, T>) -> Vec<(&String, &T)> {
    map.iter().collect()
}

/// The two independent outcomes of reading a module: `parse` of the image
/// as given (`raw`), `this_module` of `image` (the raw image without its
/// signature, or the raw image when that cannot be cut).
fn module_facts(file: &str, raw: &[u8], image: &[u8]) -> Value {
    let parse = match modcheck::parse_module(raw) {
        Ok(parsed) => json!({"ok": {
            "name": parsed.modinfo_value("name").map_or_else(|| modules::module_name(file), str::to_owned),
            "vermagic": parsed.modinfo_value("vermagic"),
            "undefined": parsed.undefined,
            "exports": pairs(&parsed.exported),
            "imports": parsed.versions,
            "modinfo": parsed.modinfo,
            "signed": parsed.signed,
        }}),
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    let this_module = match this_module_name(image) {
        Ok(name) => json!({"ok": name}),
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    json!({"parse": parse, "this_module": this_module})
}

fn file_facts(label: &str, raw: &[u8]) -> Value {
    let (image, sha256, trailer) = match strip_signature(raw) {
        Ok(image) => (
            image,
            Some(sha256_hex(image)),
            json!(if image.len() == raw.len() {
                "none"
            } else {
                "ok"
            }),
        ),
        Err(error) => (raw, None, json!({"bad": format!("{error:#}")})),
    };
    json!({"sha256": sha256, "trailer": trailer, "module": module_facts(label, raw, image)})
}

fn set_facts(set: &SetFacts, names: &[&str]) -> Result<Value> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut read = Vec::new();
    for module in set
        .loaded
        .partitions
        .iter()
        .flat_map(|partition| &partition.modules)
    {
        let label = format!("{}/{}", module.partition, module.file);
        files.insert(label.clone(), set.dir.join(&label));
        read.push(json!({"name": module.name, "file": label}));
    }
    let mut stock = Vec::new();
    for name in names {
        for path in stock_files(set.dir, name)? {
            let label = path
                .strip_prefix(set.dir)
                .ok()
                .and_then(Path::to_str)
                .with_context(|| {
                    format!(
                        "module set {}: {} is not a UTF-8 path",
                        set.name,
                        path.display()
                    )
                })?
                .to_owned();
            stock.push(json!({"key": name, "file": label}));
            files.insert(label, path);
        }
    }
    let files = files
        .into_iter()
        .map(|(label, path)| {
            let raw = fs::read(&path)
                .with_context(|| format!("module set {}: cannot read {label}", set.name))?;
            Ok((label.clone(), file_facts(&label, &raw)))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let scope: BTreeMap<&str, BTreeSet<String>> = names
        .iter()
        .map(|name| (*name, verify::provider_scope(set.loaded, name)))
        .collect();
    Ok(json!({
        "name": set.name,
        "files": files,
        "read": read,
        "stock": stock,
        "scope": scope,
    }))
}

/// `facts.json` (§ facts of the embed stage): pretty JSON with a final
/// newline, the same bytes for the same inputs.
pub fn facts(input: &FactsInput) -> Result<Vec<u8>> {
    let builtin: Vec<String> = input
        .builtin
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(modules::module_name)
        .collect();
    let built: Vec<Value> = input
        .built
        .iter()
        .map(|(file, info)| {
            json!({
                "file": file,
                "name": modules::module_name(file),
                "exports": pairs(&info.exported),
            })
        })
        .collect();
    let groups: Vec<Value> = input
        .groups
        .iter()
        .map(|group| {
            let members: Vec<Value> = group
                .members
                .iter()
                .map(|(name, raw)| {
                    let file = format!("{name}{}", modules::MODULE_SUFFIX);
                    json!({"file": file, "module": module_facts(&file, raw, raw)})
                })
                .collect();
            let crcs: BTreeMap<&String, Vec<(&String, &String)>> = group
                .computed
                .crcs
                .iter()
                .map(|(name, table)| (name, pairs(table)))
                .collect();
            json!({
                "id": group.id,
                "name": group.name,
                "members": members,
                "crcs": crcs,
                "complete": group.computed.complete,
                "msm": pairs(group.msm),
            })
        })
        .collect();
    let names: BTreeSet<&str> = input
        .groups
        .iter()
        .flat_map(|group| group.members.iter().map(|(name, _)| name.as_str()))
        .collect();
    let names: Vec<&str> = names.into_iter().collect();
    let sets = input
        .sets
        .iter()
        .map(|set| set_facts(set, &names))
        .collect::<Result<Vec<_>>>()?;
    let facts = json!({
        "schema_version": FACTS_SCHEMA_VERSION,
        "kernel": {
            "exports": pairs(input.vmlinux),
            "builtin": builtin,
            "built": built,
            "not_loaded": input.not_loaded,
        },
        "groups": groups,
        "sets": sets,
    });
    Ok((serde_json::to_string_pretty(&facts)? + "\n").into_bytes())
}

/// Reads every module set of a build with [`verify::read_set`], in order,
/// and stops at the first error, which names the set and its files by
/// their set-relative labels (`<partition>/<file>`).
pub fn read_sets(home: &Home, names: &[String]) -> Result<Vec<LoadedSet>> {
    let mut sets = Vec::new();
    for name in names {
        let loaded = verify::read_set(home, name).map_err(|err| {
            let dir = moduleset::module_set_dir(home, name)
                .map(|dir| format!("{}/", dir.display()))
                .unwrap_or_default();
            let text = format!("{err:#}");
            let text = if dir.is_empty() {
                text
            } else {
                text.replace(&dir, "")
            };
            anyhow::anyhow!("module set {name}: {text}")
        })?;
        sets.push(loaded);
    }
    Ok(sets)
}

/// The module groups of a resolution: the device's module sets in order
/// (`build.sets`) and the selected groups that lunar builds, from the
/// device layers (lock rows and the index; no clone, no installed set).
#[derive(Debug, Clone, Default)]
pub struct ModuleGroups {
    pub sets: Vec<String>,
    pub groups: Vec<ResolvedGroup>,
}

impl ModuleGroups {
    /// The groups of `device` built by lunar and its module sets.
    pub fn of(device: Option<&ResolvedDevice>) -> ModuleGroups {
        ModuleGroups {
            sets: device.map(|d| d.module_sets.clone()).unwrap_or_default(),
            groups: crate::build::device_groups(device),
        }
    }

    /// The groups as the plan hooks see them, `{id, vendor}`: a group of a
    /// source repository vendor is that vendor's, a directory of a
    /// repository with features (lunar's or another one) the vendor that
    /// owns it in `index`. Each plan hook gets the groups of its scope
    /// ([`crate::plugin::hook::Scope::sees_group`]).
    pub fn hook_groups(&self, index: &VendorIndex) -> Vec<HookGroup> {
        self.groups
            .iter()
            .map(|group| HookGroup {
                id: group.id.clone(),
                name: None,
                vendor: group_vendor(index, group),
                members: None,
                providers: None,
            })
            .collect()
    }

    /// The resolution checks of the groups: with lunar-built groups, no
    /// unsafe key may be on (`unsafe_keys`), and the device needs module
    /// sets, each named once.
    pub fn check(&self, profile: &str, unsafe_keys: &[String]) -> Result<(), ConfigError> {
        let Some(first) = self.groups.first() else {
            return Ok(());
        };
        let mut problems = Vec::new();
        for key in unsafe_keys {
            problems.push(format!(
                "profile {profile}: swapping modules cannot be combined with the unsafe key [unsafe] {key} (a build with an unsafe key never swaps module images)"
            ));
        }
        if self.sets.is_empty() {
            problems.push(format!(
                "profile {profile}: module group {} needs an allowlisted module set",
                first.id
            ));
        }
        for (index, name) in self.sets.iter().enumerate() {
            if self.sets[..index].contains(name) {
                problems.push(format!("module set {name} is listed more than once"));
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(ConfigError::many(problems)
            .with_hint("name device and stock in the profile, and turn off the unsafe keys of a build with module groups")
            .with_next(format!("lunar profile show {profile} --resolved")))
    }
}

/// The vendor of a lunar-built group.
pub fn group_vendor(index: &VendorIndex, group: &ResolvedGroup) -> String {
    group
        .location
        .vendor
        .clone()
        .unwrap_or_else(|| index.vendor_of(&group.id).to_string())
}

/// The build-time checks of the groups, after `modgroup::prepare` and
/// before any msm or DDK work: every module set is installed and of the
/// source's release line when the locked catalog does not say its line
/// (`known` tells), every group supports `branch`, group ids are unique and
/// so are the modules the groups replace. Then every set is read with
/// [`read_sets`]; the first error stops the build.
pub fn build_time_checks(
    home: &Home,
    branch: &str,
    flavor: &str,
    jobs: &[GroupJob],
    sets: &[String],
    known: &dyn Fn(&str) -> bool,
) -> Result<Vec<LoadedSet>> {
    let mut problems = Vec::new();
    for name in sets {
        let dir = moduleset::module_set_dir(home, name)?;
        if !dir.is_dir() {
            problems.push(format!(
                "module set {name} does not exist ({} is not a directory); import it with `lunar modules extract`",
                dir.display()
            ));
            continue;
        }
        if known(name) {
            continue;
        }
        match moduleset::load(home, name) {
            Ok(meta) if meta.flavor != flavor => problems.push(format!(
                "{} the source is {flavor} and module set {name} is {}",
                crate::build::preflight::codes::E_FLAVOR,
                meta.flavor
            )),
            Ok(_) => {}
            Err(err) => problems.push(format!("module set {name}: {err:#}")),
        }
    }
    let mut members: BTreeMap<&str, &str> = BTreeMap::new();
    for (index, job) in jobs.iter().enumerate() {
        let id = &job.manifest.id;
        if let Some(other) = jobs[..index].iter().find(|j| &j.manifest.id == id) {
            problems.push(format!(
                "module groups {} and {} both have id {id}; a group id names one group",
                other.dir, job.dir
            ));
        }
        if !job.manifest.branches.iter().any(|b| b == branch) {
            problems.push(format!(
                "module group {} supports {}, not {branch}",
                job.dir,
                job.manifest.branches.join(", ")
            ));
        }
        for member in &job.manifest.replaces {
            if let Some(other) = members.insert(member, id) {
                problems.push(format!(
                    "member {member} is in groups {other} and {id}; member names must be unique"
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(ConfigError::many(problems)
            .with_hint(
                "install the device's module sets and fix the module groups the device layers name",
            )
            .with_next("lunar modules list")
            .into());
    }
    read_sets(home, sets)
}

/// What the embed stage of a build runs with, from its resolution.
#[derive(Debug)]
pub struct EmbedJob {
    pub index: VendorIndex,
    pub hooks: EmbedHooks,
    pub keys: CheckedKeys,
    pub build: HookBuild,
    /// The selected builtin features with `generated` entries, in plan
    /// order.
    pub targets: Vec<String>,
    /// The lunar-built groups, prepared, each with its vendor.
    pub groups: Vec<(GroupJob, String)>,
    /// The module sets of `build.sets`, read at build time.
    pub sets: Vec<LoadedSet>,
}

impl EmbedJob {
    /// The groups as round 1 (`members` `None`) or round 2 (`built`)
    /// gives them to the consumer's plugin.
    pub fn hook_groups(&self, built: Option<&[BuiltGroup]>) -> Vec<HookGroup> {
        self.groups
            .iter()
            .enumerate()
            .map(|(index, (job, vendor))| HookGroup {
                id: job.dir.clone(),
                name: Some(job.manifest.id.clone()),
                vendor: vendor.clone(),
                members: built.map(|built| {
                    built[index]
                        .members
                        .iter()
                        .map(|(name, _)| name.clone())
                        .collect()
                }),
                providers: built.map(|_| job.manifest.stock_providers.clone()),
            })
            .collect()
    }

    /// The revision of plugin `name` for build.json: the locked vendor
    /// commit, or for a working tree the digest of its files, with the
    /// origin `worktree`.
    pub fn revision(&self, name: &str) -> Result<(String, &'static str)> {
        let plugin = self
            .hooks
            .plugins
            .plugins
            .iter()
            .find(|p| p.plugin.name == name)
            .with_context(|| format!("plugin {name} is not a hook plugin of this build"))?;
        match &plugin.plugin.origin {
            Origin::Vendor { commit, .. } if !commit.is_empty() => Ok((commit.clone(), "locked")),
            _ => Ok((
                crate::plugin::cargo::content_key(&plugin.plugin.dir)?,
                "worktree",
            )),
        }
    }
}

/// One blob of build.json's `embedded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbeddedRecord {
    pub feature: String,
    pub module: String,
    /// The group's directory ID and the `id` of its group.toml.
    pub group: EmbeddedGroup,
    pub raw_sha256: String,
    pub sha256: String,
    pub size: u64,
    pub zst_sha256: String,
    pub zst_size: u64,
    pub plugin: String,
    pub from: String,
    /// The locked vendor commit, or the digest of a working tree plugin.
    pub revision: String,
    /// `locked` or `worktree`.
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbeddedGroup {
    pub id: String,
    pub name: String,
}

/// What an embed plugin left in build.json: its round-2 `record` and the
/// sha256 of its round-2 log.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EmbedPluginRecord {
    pub record: Option<Value>,
    pub log: Option<String>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fmt::Write as _;

    use object::write::{Object as WriteObject, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
    };

    use crate::kmi;

    const TAIL: &str = "SMP preempt mod_unload modversions aarch64";
    const CONFIG: &str = "CONFIG_SMP=y\nCONFIG_PREEMPT_BUILD=y\nCONFIG_PREEMPT=y\nCONFIG_MODULE_UNLOAD=y\nCONFIG_MODVERSIONS=y\n# CONFIG_RANDSTRUCT is not set\nCONFIG_MODULE_SIG_HASH=\"sha1\"\n";
    const SIGNATURE: &[u8] = &[7; 16];
    const CRC_A: &str = "0x0000000a";
    const CRC_B: &str = "0x0000000b";
    /// The canonical facts of the synthetic module sets; the vendor's
    /// module-swap plugin reads a byte copy as its fixture.
    const FACTS_GOLDEN: &str = "tests/golden/embed/facts.json";

    pub(crate) fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunar-embed-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(root: &Path, relative: &str, bytes: impl AsRef<[u8]>) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
    }

    pub(crate) fn module_object(
        this_module: Option<&str>,
        modinfo: &[&str],
    ) -> WriteObject<'static> {
        let mut obj =
            WriteObject::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        let info = obj.add_section(Vec::new(), b".modinfo".to_vec(), SectionKind::ReadOnlyData);
        let mut bytes = Vec::new();
        for entry in modinfo {
            bytes.extend(entry.as_bytes());
            bytes.push(0);
        }
        obj.append_section_data(info, &bytes, 1);
        if let Some(this_module) = this_module {
            let this = obj.add_section(
                Vec::new(),
                THIS_MODULE_SECTION.as_bytes().to_vec(),
                SectionKind::Data,
            );
            let mut data = vec![0u8; 1088];
            data[THIS_MODULE_NAME_OFFSET..THIS_MODULE_NAME_OFFSET + this_module.len()]
                .copy_from_slice(this_module.as_bytes());
            obj.append_section_data(this, &data, 64);
        }
        obj
    }

    fn module(this_module: &str, modinfo: &[&str]) -> Vec<u8> {
        module_object(Some(this_module), modinfo).write().unwrap()
    }

    pub(crate) fn good(name: &str) -> Vec<u8> {
        module(
            name,
            &[
                &format!("vermagic=6.1.68-android14-11 {TAIL}"),
                &format!("name={name}"),
            ],
        )
    }

    pub(crate) fn signed(image: &[u8], sig: &[u8]) -> Vec<u8> {
        let mut data = image.to_vec();
        data.extend(sig);
        data.extend([0, 0, PKEY_ID_PKCS7, 0, 0, 0, 0, 0]);
        data.extend((sig.len() as u32).to_be_bytes());
        data.extend(modcheck::SIGNATURE_MARKER);
        data
    }

    fn info(
        undefined: &[&str],
        exported: &[(&str, &str)],
        versions: &[(&str, &str)],
        modinfo: &[(&str, &str)],
    ) -> ModuleInfo {
        ModuleInfo {
            undefined: undefined.iter().map(|s| s.to_string()).collect(),
            exported: exported
                .iter()
                .map(|(s, c)| (s.to_string(), Some(c.to_string())))
                .collect(),
            versions: versions
                .iter()
                .map(|(s, c)| (s.to_string(), c.to_string()))
                .collect(),
            modinfo: modinfo
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            signed: false,
        }
    }

    /// An ELF module that parses back to `info`.
    fn elf(this_module: Option<&str>, info: &ModuleInfo) -> Vec<u8> {
        let modinfo: Vec<_> = info
            .modinfo
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let modinfo: Vec<_> = modinfo.iter().map(String::as_str).collect();
        let mut object = module_object(this_module, &modinfo);
        if !info.versions.is_empty() {
            let section = object.add_section(
                Vec::new(),
                b"__versions".to_vec(),
                SectionKind::ReadOnlyData,
            );
            for (symbol, crc) in &info.versions {
                let crc = u64::from_str_radix(crc.trim_start_matches("0x"), 16).unwrap();
                object.append_section_data(section, &modcheck::synth::entry(crc, symbol), 8);
            }
        }
        let mut symbol = |name: &str, section, value| {
            let undefined = section == SymbolSection::Undefined;
            object.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size: 0,
                kind: if undefined {
                    SymbolKind::Unknown
                } else {
                    SymbolKind::Data
                },
                scope: if undefined {
                    SymbolScope::Unknown
                } else {
                    SymbolScope::Dynamic
                },
                weak: false,
                section,
                flags: SymbolFlags::None,
            });
        };
        for name in &info.undefined {
            symbol(name, SymbolSection::Undefined, 0);
        }
        for (name, crc) in &info.exported {
            symbol(&format!("__ksymtab_{name}"), SymbolSection::Absolute, 0);
            if let Some(crc) = crc {
                let value = u64::from_str_radix(crc.trim_start_matches("0x"), 16).unwrap();
                symbol(&format!("__crc_{name}"), SymbolSection::Absolute, value);
            }
        }
        let bytes = object.write().unwrap();
        let bytes = if info.signed {
            signed(&bytes, SIGNATURE)
        } else {
            bytes
        };
        assert_eq!(&modcheck::parse_module(&bytes).unwrap(), info);
        bytes
    }

    fn named_info(
        name: &str,
        undefined: &[&str],
        exports: &[(&str, &str)],
        imports: &[(&str, &str)],
    ) -> ModuleInfo {
        info(
            undefined,
            exports,
            imports,
            &[
                ("name", name),
                (
                    "vermagic",
                    "6.1.68-android14-11 SMP preempt mod_unload modversions aarch64",
                ),
            ],
        )
    }

    fn broken_versions(name: &str) -> Vec<u8> {
        let mut object = module_object(Some(name), &[&format!("name={name}")]);
        let section = object.add_section(
            Vec::new(),
            b"__versions".to_vec(),
            SectionKind::ReadOnlyData,
        );
        object.append_section_data(section, &[0], 1);
        object.write().unwrap()
    }

    /// Three module sets: `set-b` carries `radio` in two partitions with a
    /// stale CRC in one, `set-a` signs `radio`, gives `wifi-client` a bad
    /// trailer and has a `system_dlkm` its metadata omits (malformed, and
    /// listed with `read_error`), `set-c` is plain.
    pub(crate) fn synthetic_sets(home: &Home, read_error: bool) -> Vec<String> {
        let anchor = elf(
            Some("anchor"),
            &named_info("anchor", &[], &[("boot_api", CRC_A)], &[]),
        );
        let radio = named_info("radio", &[], &[], &[]);
        let radio_image = elf(Some("radio"), &radio);
        let mut early_radio = radio.clone();
        early_radio
            .versions
            .push(("kernel_api".into(), CRC_B.into()));
        let wifi = elf(
            Some("wifi_client"),
            &named_info(
                "wifi_client",
                &["boot_api", "kernel_api"],
                &[],
                &[
                    ("kernel_api", CRC_A),
                    ("boot_api", CRC_B),
                    ("old_api", CRC_A),
                ],
            ),
        );
        let mut names = Vec::new();
        for (index, name) in ["set-b", "set-a", "set-c"].into_iter().enumerate() {
            let dir = moduleset::module_set_dir(home, name).unwrap();
            write_file(&dir, "vendor_boot/anchor.ko", &anchor);
            write_file(&dir, "vendor_boot/modules.load", "anchor.ko\n");
            if index == 0 {
                write_file(
                    &dir,
                    "vendor_boot/radio.ko",
                    elf(Some("radio"), &early_radio),
                );
            }
            let image = match index {
                0 => elf(None, &radio),
                1 => signed(&radio_image, SIGNATURE),
                _ => radio_image.clone(),
            };
            write_file(&dir, "vendor_dlkm/radio.ko", image);
            let mut wifi_image = wifi.clone();
            if index == 1 {
                wifi_image.extend([0; 12]);
                wifi_image.extend(modcheck::SIGNATURE_MARKER);
            }
            write_file(&dir, "vendor_dlkm/wifi-client.ko", wifi_image);
            if index == 1 {
                write_file(&dir, "system_dlkm/radio.ko", broken_versions("radio"));
            }
            let mut meta = format!(
                "name = \"{name}\"\nflavor = \"gki\"\nextracted_at = \"\"\ntool_version = \"\"\nsources = []\n[partitions]\n"
            );
            for partition in verify::PARTITIONS {
                if partition == "system_dlkm" && !(index == 1 && read_error) {
                    continue;
                }
                let module_count = fs::read_dir(dir.join(partition))
                    .unwrap()
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "ko"))
                    .count();
                let load_count = usize::from(partition == "vendor_boot");
                writeln!(
                    meta,
                    "{partition} = {{ modules = {module_count}, load_lines = {load_count}, module_sha256 = {{}}, list_sha256 = {{}} }}"
                )
                .unwrap();
            }
            write_file(&dir, moduleset::META_FILE, meta);
            names.push(name.to_string());
        }
        names
    }

    /// The members of the synthetic groups `wifi` (`wifi_client`, which
    /// imports `shared`) and `bt` (`radio`, which exports it).
    pub(crate) fn synthetic_groups() -> Vec<(&'static str, &'static str, Vec<u8>, Computed)> {
        let mut wifi = named_info(
            "wifi_client",
            &["boot_api", "kernel_api"],
            &[],
            &[("kernel_api", CRC_A), ("boot_api", CRC_A)],
        );
        wifi.versions.push(("shared".into(), CRC_A.into()));
        let mut radio = named_info("radio", &[], &[], &[]);
        radio.exported.insert("shared".into(), Some(CRC_A.into()));
        let computed = Computed {
            crcs: [("anchor".into(), [("boot_api".into(), CRC_A.into())].into())].into(),
            complete: ["anchor".into()].into(),
        };
        vec![
            (
                "wifi",
                "wifi_client",
                elf(Some("wifi_client"), &wifi),
                computed,
            ),
            (
                "bt",
                "radio",
                elf(Some("radio"), &radio),
                Computed::default(),
            ),
        ]
    }

    #[test]
    fn facts_of_the_synthetic_sets_match_the_golden() {
        let dir = test_dir("facts");
        let home = Home::new(dir.join("home"));
        let names = synthetic_sets(&home, false);
        let loaded = read_sets(&home, &names).unwrap();
        let vmlinux: BTreeMap<String, String> = kmi::parse_symvers(
            "0XA\tkernel_api\tvmlinux\tEXPORT_SYMBOL\n0xB\tother\tmodule\tEXPORT_SYMBOL\n",
        )
        .into_iter()
        .filter(|(_, export)| export.module == "vmlinux")
        .map(|(name, export)| (name, export.crc))
        .collect();
        let mut late = named_info("foo_bar", &[], &[], &[]);
        late.exported.insert("shared".into(), None);
        let built: Vec<(String, ModuleInfo)> = [
            (
                "z-first.ko",
                named_info("z_first", &[], &[("shared", CRC_A)], &[]),
            ),
            ("foo-bar.ko", late),
        ]
        .into_iter()
        .map(|(file, info)| {
            let bytes = elf(Some(&modules::module_name(file)), &info);
            (file.to_string(), modcheck::parse_module(&bytes).unwrap())
        })
        .collect();
        let msm: BTreeMap<String, String> =
            kmi::parse_symvers("0xa\tboot_api\tanchor\tEXPORT_SYMBOL\n")
                .into_iter()
                .map(|(name, export)| (name, export.crc))
                .collect();
        let groups = synthetic_groups();
        let members: Vec<Vec<(String, Vec<u8>)>> = groups
            .iter()
            .map(|(_, name, raw, _)| vec![(name.to_string(), raw.clone())])
            .collect();
        let ids: Vec<String> = groups
            .iter()
            .map(|(group, ..)| format!("groups/demo/{group}"))
            .collect();
        let group_facts: Vec<GroupFacts> = groups
            .iter()
            .zip(&members)
            .zip(&ids)
            .map(|(((name, _, _, computed), members), id)| GroupFacts {
                id,
                name,
                members,
                computed,
                msm: &msm,
            })
            .collect();
        let dirs: Vec<PathBuf> = names
            .iter()
            .map(|name| moduleset::module_set_dir(&home, name).unwrap())
            .collect();
        let sets: Vec<SetFacts> = names
            .iter()
            .zip(&dirs)
            .zip(&loaded)
            .map(|((name, dir), loaded)| SetFacts { name, dir, loaded })
            .collect();
        let written = facts(&FactsInput {
            vmlinux: &vmlinux,
            builtin: "",
            built: &built,
            not_loaded: &[],
            groups: &group_facts,
            sets: &sets,
        })
        .unwrap();
        let golden = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(FACTS_GOLDEN)).unwrap();
        assert!(
            written == golden,
            "facts.json differs from {FACTS_GOLDEN}:\n{}",
            String::from_utf8_lossy(&written)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_malformed_set_stops_the_read_with_set_relative_labels() {
        let dir = test_dir("read-error");
        let home = Home::new(dir.join("home"));
        let names = synthetic_sets(&home, true);
        let err = format!("{:#}", read_sets(&home, &names).unwrap_err());
        assert_eq!(
            err,
            "module set set-a: cannot parse system_dlkm/radio.ko: __versions has 1 bytes, which is not a multiple of 64"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A prepared group `dir` with manifest id `id` that replaces
    /// `replaces`, for the build-time checks.
    pub(crate) fn group_job(dir: &str, id: &str, replaces: &[&str]) -> GroupJob {
        let mut manifest =
            crate::build::modgroup::GroupManifest::parse(crate::build::modgroup::tests::SAMPLE)
                .unwrap();
        manifest.id = id.to_string();
        manifest.replaces = replaces.iter().map(ToString::to_string).collect();
        GroupJob {
            dir: dir.to_string(),
            origin: None,
            manifest,
            files: BTreeMap::new(),
            externals: BTreeMap::new(),
            trees: BTreeMap::new(),
            clang_commit: String::new(),
            clang_version: String::new(),
        }
    }

    const BRANCH: &str = "android14-6.1";

    #[test]
    fn a_malformed_first_or_later_set_stops_the_build_time_checks() {
        let dir = test_dir("build-time-read");
        let home = Home::new(dir.join("home"));
        let names = synthetic_sets(&home, true);
        let jobs = [group_job("g/wlan", "wlan", &["wifi_client"])];
        // set-a is malformed: later in the device's order, then first.
        let first = vec![names[1].clone(), names[0].clone(), names[2].clone()];
        for sets in [names.clone(), first] {
            let err =
                build_time_checks(&home, BRANCH, "gki", &jobs, &sets, &|_| false).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                "module set set-a: cannot parse system_dlkm/radio.ko: __versions has 1 bytes, which is not a multiple of 64"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn build_time_checks_refuse_missing_sets_other_lines_and_clashing_groups() {
        let dir = test_dir("build-time-checks");
        let home = Home::new(dir.join("home"));
        let names = synthetic_sets(&home, false);
        let wlan = group_job("g/wlan", "wlan", &["wifi_client"]);
        let check = |jobs: &[GroupJob], sets: &[String], flavor: &str, known: bool| {
            build_time_checks(&home, BRANCH, flavor, jobs, sets, &|_| known)
                .map(|sets| sets.len())
                .map_err(|err| format!("{err:#}"))
        };
        assert_eq!(
            check(std::slice::from_ref(&wlan), &names, "gki", false),
            Ok(3)
        );
        // A set that is not installed.
        let mut missing = names.clone();
        missing.push("set-z".to_string());
        let err = check(std::slice::from_ref(&wlan), &missing, "gki", false).unwrap_err();
        assert!(
            err.contains("module set set-z does not exist")
                && err.contains("lunar modules extract"),
            "{err}"
        );
        // An installed set of the other release line, unless the locked
        // catalog says its line (the resolution checks those).
        let err = check(std::slice::from_ref(&wlan), &names, "ogki", false).unwrap_err();
        assert!(
            err.contains("E-FLAVOR the source is ogki and module set set-b is gki"),
            "{err}"
        );
        assert!(check(std::slice::from_ref(&wlan), &names, "ogki", true).is_ok());
        // A group of another branch.
        let mut other = group_job("g/bt", "bt", &["radio"]);
        other.manifest.branches = vec!["android15-6.6".to_string()];
        let err = check(&[wlan.clone(), other], &names, "gki", false).unwrap_err();
        assert!(
            err.contains("module group g/bt supports android15-6.6, not android14-6.1"),
            "{err}"
        );
        // Two groups with one manifest id.
        let twin = group_job("g/wlan2", "wlan", &["radio"]);
        let err = check(&[wlan.clone(), twin], &names, "gki", false).unwrap_err();
        assert!(
            err.contains("module groups g/wlan and g/wlan2 both have id wlan"),
            "{err}"
        );
        // One member in two groups.
        let shared = group_job("g/bt", "bt", &["radio", "wifi_client"]);
        let err = check(&[wlan, shared], &names, "gki", false).unwrap_err();
        assert!(
            err.contains("member wifi_client is in groups wlan and bt"),
            "{err}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn module_groups_refuse_unsafe_keys_and_missing_or_repeated_sets() {
        let groups = |sets: &[&str], with_group: bool| ModuleGroups {
            sets: sets.iter().map(ToString::to_string).collect(),
            groups: if with_group {
                vec![ResolvedGroup {
                    id: "g/wlan".to_string(),
                    location: Default::default(),
                    built_by: crate::config::module_groups::BuiltBy::Lunar,
                    config: Vec::new(),
                    exclude_modules: Vec::new(),
                }]
            } else {
                Vec::new()
            },
        };
        let err = |groups: ModuleGroups, keys: &[String]| {
            groups.check("p", keys).unwrap_err().to_string()
        };
        assert!(groups(&["d-1"], true).check("p", &[]).is_ok());
        let unsafe_key = ["force_module_load".to_string()];
        assert!(
            err(groups(&["d-1"], true), &unsafe_key)
                .contains("cannot be combined with the unsafe key [unsafe] force_module_load"),
        );
        assert!(
            err(groups(&[], true), &[])
                .contains("module group g/wlan needs an allowlisted module set")
        );
        assert!(
            err(groups(&["d-1", "d-2", "d-1"], true), &[])
                .contains("module set d-1 is listed more than once")
        );
        // Without groups lunar builds none of this applies: an unsafe key,
        // and any number of sets, even repeated.
        let many: Vec<String> = (0..31).map(|n| format!("d-{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(groups(&many, false).check("p", &unsafe_key).is_ok());
        assert!(groups(&["d-1", "d-1"], false).check("p", &[]).is_ok());
        // With groups the core does not limit the count; the embed plugin
        // decides how many sets it reads.
        assert!(groups(&many, true).check("p", &[]).is_ok());
    }

    #[test]
    fn strip_signature_returns_an_unsigned_image_unchanged() {
        let image = b"\x7fELF unsigned image".to_vec();
        assert_eq!(strip_signature(&image).unwrap(), &image[..]);
        // Only the marker, nothing before it: info->len > markerlen fails.
        let marker = modcheck::SIGNATURE_MARKER;
        assert_eq!(strip_signature(marker).unwrap(), marker);
    }

    #[test]
    fn strip_signature_cuts_a_pkcs7_signature() {
        let image = b"\x7fELF module body".to_vec();
        let data = signed(&image, &[0xaa; 300]);
        assert_eq!(strip_signature(&data).unwrap(), &image[..]);
        // An empty signature is allowed by mod_check_sig().
        assert_eq!(strip_signature(&signed(&image, &[])).unwrap(), &image[..]);
    }

    #[test]
    fn strip_signature_rejects_a_malformed_signature() {
        let image = b"\x7fELF module body".to_vec();
        let mut data = signed(&image, &[0xaa; 8]);
        let at = data.len() - modcheck::SIGNATURE_MARKER.len() - 4;
        // sig_len reaching past the start of the file
        data[at..at + 4].copy_from_slice(&1000u32.to_be_bytes());
        assert!(strip_signature(&data).is_err());
        // id_type other than PKCS#7
        let mut data = signed(&image, &[0xaa; 8]);
        let at = data.len() - modcheck::SIGNATURE_MARKER.len() - SIGNATURE_INFO_LEN;
        data[at + 2] = 1;
        assert!(strip_signature(&data).is_err());
        // a nonzero padding byte
        let mut data = signed(&image, &[0xaa; 8]);
        data[at + 6] = 1;
        assert!(strip_signature(&data).is_err());
        // too short to hold struct module_signature
        let mut data = b"short".to_vec();
        data.extend(modcheck::SIGNATURE_MARKER);
        assert!(strip_signature(&data).is_err());
    }

    #[test]
    fn vermagic_tail_follows_vermagic_h() {
        assert_eq!(vermagic_tail(CONFIG, "arm64").unwrap(), TAIL);
        assert_eq!(
            vermagic_tail(
                "CONFIG_SMP=y\nCONFIG_PREEMPT_RT=y\nCONFIG_MODULE_UNLOAD=y\n",
                "arm64"
            )
            .unwrap(),
            "SMP preempt_rt mod_unload aarch64"
        );
        assert_eq!(vermagic_tail("", "arm64").unwrap(), "aarch64");
        assert!(vermagic_tail(&format!("{CONFIG}CONFIG_RANDSTRUCT=y\n"), "arm64").is_err());
        assert!(vermagic_tail(CONFIG, "x86_64").is_err());
    }

    #[test]
    fn the_signing_hash_comes_from_the_config() {
        assert_eq!(
            sig_hash("CONFIG_MODULE_SIG_SHA1=y\nCONFIG_MODULE_SIG_HASH=\"sha1\"\n").unwrap(),
            "sha1"
        );
        assert!(sig_hash("CONFIG_MODULE_SIG=y\n").is_err());
        assert!(sig_hash("CONFIG_MODULE_SIG_HASH=\"sha1 x\"\n").is_err());
    }

    #[test]
    fn n1_names_must_agree() {
        assert!(check_names("wifi_ctrl", &good("wifi_ctrl"), "the replacement").is_empty());
        let wrong_this = module("other", &["name=wifi_ctrl"]);
        let problems = check_names("wifi_ctrl", &wrong_this, "the replacement");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("N1:"), "{problems:?}");
        let wrong_modinfo = module("wifi_ctrl", &["name=other"]);
        assert_eq!(check_names("wifi_ctrl", &wrong_modinfo, "x").len(), 1);
        assert_eq!(check_names("wifi_ctrl", &good("net_utils"), "x").len(), 2);
    }

    #[test]
    fn n7_vermagic_tail_must_match() {
        assert!(check_vermagic("m", &good("m"), TAIL).is_none());
        let other = module("m", &["vermagic=6.1.68 SMP mod_unload aarch64", "name=m"]);
        let problem = check_vermagic("m", &other, TAIL).unwrap();
        assert!(problem.starts_with("N7:"), "{problem}");
        assert!(check_vermagic("m", &module("m", &["name=m"]), TAIL).is_some());
    }

    /// A fake runner of the signing tools: `llvm-strip` leaves the file,
    /// `sign-file` appends a signature (or not, with `sign` false), `zstd`
    /// writes an uncompressed zstd frame of the file.
    pub(crate) fn fake_tools(
        host: PathBuf,
        view: PathBuf,
        sign: bool,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) -> impl FnMut(&str, Vec<String>) -> Result<()> {
        move |name: &str, argv: Vec<String>| {
            calls.borrow_mut().push(name.to_string());
            let host_of = |arg: &str| host.join(Path::new(arg).strip_prefix(&view).unwrap());
            match argv[0].as_str() {
                "llvm-strip" => {}
                "zstd" => {
                    let frame = ruzstd::encoding::compress_to_vec(
                        fs::read(host_of(&argv[5]))?.as_slice(),
                        ruzstd::encoding::CompressionLevel::Uncompressed,
                    );
                    fs::write(host_of(&argv[7]), frame)?;
                }
                _ if sign => {
                    let ko = host_of(&argv[4]);
                    let data = fs::read(&ko)?;
                    fs::write(&ko, signed(&data, SIGNATURE))?;
                }
                _ => {}
            }
            Ok(())
        }
    }

    fn sign_with(
        dir: &Path,
        products: &[Product],
        sign_tool: bool,
    ) -> (Result<Vec<SignedModule>>, Vec<String>) {
        let host = dir.join("out/lunar-embed");
        let view = PathBuf::from("/out/lunar-embed");
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut run = fake_tools(host.clone(), view.clone(), sign_tool, calls.clone());
        let result = sign(
            products,
            &mut Signing {
                host_dir: &host,
                view_dir: &view,
                sign_file: "/out/scripts/sign-file",
                pem: "/out/certs/signing_key.pem",
                x509: "/out/certs/signing_key.x509",
                config: CONFIG,
                arch: "arm64",
                run: &mut run,
            },
        );
        let calls = calls.borrow().clone();
        (result, calls)
    }

    /// Signs `products` with the fake tools, but `zstd` compresses a file
    /// that changed after the checks (`changed`) or leaves bytes after its
    /// frame.
    fn sign_tampered(dir: &Path, products: &[Product], changed: bool) -> Result<Vec<SignedModule>> {
        let host = dir.join("out/lunar-embed");
        let view = PathBuf::from("/out/lunar-embed");
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut tools = fake_tools(host.clone(), view.clone(), true, calls);
        let mut run = |name: &str, argv: Vec<String>| -> Result<()> {
            let host_of = |arg: &str| host.join(Path::new(arg).strip_prefix(&view).unwrap());
            let zstd = argv[0] == "zstd";
            let (ko, zst) = if zstd {
                (host_of(&argv[5]), host_of(&argv[7]))
            } else {
                (PathBuf::new(), PathBuf::new())
            };
            if zstd && changed {
                let mut data = fs::read(&ko)?;
                data.extend(b"appended");
                fs::write(&ko, data)?;
            }
            tools(name, argv)?;
            if zstd && !changed {
                let mut frame = fs::read(&zst)?;
                frame.extend(b"trailing");
                fs::write(&zst, frame)?;
            }
            Ok(())
        };
        sign(
            products,
            &mut Signing {
                host_dir: &host,
                view_dir: &view,
                sign_file: "/out/scripts/sign-file",
                pem: "/out/certs/signing_key.pem",
                x509: "/out/certs/signing_key.x509",
                config: CONFIG,
                arch: "arm64",
                run: &mut run,
            },
        )
    }

    #[test]
    fn a_blob_must_decompress_to_exactly_the_checked_signed_bytes() {
        let dir = test_dir("sign-zst");
        let products = [Product {
            group: "groups/demo/wifi".to_string(),
            name: "net0".to_string(),
            raw: good("net0"),
        }];
        let err = sign_tampered(&dir, &products, true).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "net0.ko.zst does not decompress to the signed net0.ko that lunar checked; nothing is embedded"
        );
        let err = sign_tampered(&dir, &products, false).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "cannot decompress net0.ko.zst: 8 bytes follow its zstd frame"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn members_are_signed_checked_and_compressed_from_their_captured_bytes() {
        let dir = test_dir("sign");
        // A stale file of an earlier build is removed with the directory.
        write_file(&dir, "out/lunar-embed/stale.ko", "x");
        let raw = good("net0");
        let products = [Product {
            group: "groups/demo/wifi".to_string(),
            name: "net0".to_string(),
            raw: raw.clone(),
        }];
        let (result, calls) = sign_with(&dir, &products, true);
        let signed_modules = result.unwrap();
        assert_eq!(
            calls,
            ["embed-strip-net0", "embed-sign-net0", "embed-zstd-net0"]
        );
        let module = &signed_modules[0];
        let signed_bytes = signed(&raw, SIGNATURE);
        assert_eq!(module.raw_sha256, sha256_hex(&raw));
        assert_eq!(module.sha256, sha256_hex(&signed_bytes));
        assert_eq!(module.size, signed_bytes.len() as u64);
        assert!(module.zst.ends_with(&signed_bytes));
        assert!(!dir.join("out/lunar-embed/stale.ko").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn every_failed_module_check_is_listed() {
        let dir = test_dir("sign-checks");
        let products = [
            Product {
                group: "g".to_string(),
                name: "a".to_string(),
                raw: good("b"),
            },
            Product {
                group: "g".to_string(),
                name: "c".to_string(),
                raw: module("c", &["name=c", "vermagic=6.1 SMP aarch64"]),
            },
        ];
        let err = format!("{:#}", sign_with(&dir, &products, true).0.unwrap_err());
        assert!(err.starts_with("3 module checks failed"), "{err}");
        assert!(err.contains("N1: the replacement of member a"), "{err}");
        assert!(err.contains("N7: the replacement of c"), "{err}");
        let err = format!(
            "{:#}",
            sign_with(&dir, &products[1..], false).0.unwrap_err()
        );
        assert!(
            err.contains("member c of g has no signature after signing"),
            "{err}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_product_that_is_a_link_is_never_read_or_signed() {
        let dir = test_dir("capture");
        let work = dir.join("work");
        write_file(&work, "build/net0/cld/real.ko", good("net0"));
        std::os::unix::fs::symlink("real.ko", work.join("build/net0/cld/net0.ko")).unwrap();
        let err = capture(&work, "build/net0/cld/net0.ko").unwrap_err();
        assert!(
            format!("{err:#}").contains("never through a link"),
            "{err:#}"
        );
        // A link at a directory on the way is refused too.
        std::os::unix::fs::symlink("cld", work.join("build/net0/linked")).unwrap();
        assert!(capture(&work, "build/net0/linked/real.ko").is_err());
        assert_eq!(
            capture(&work, "build/net0/cld/real.ko").unwrap(),
            good("net0")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn every_blob_must_be_in_the_final_image() {
        let mut blob = ZSTD_MAGIC.to_vec();
        blob.extend(b"payload");
        let mut image = b"kernel".to_vec();
        image.extend(&ZSTD_MAGIC);
        image.extend(&blob);
        image.extend(b"tail");
        check_image(&image, &[("a", &blob)]).unwrap();
        let mut other = ZSTD_MAGIC.to_vec();
        other.extend(b"payloaD");
        let err = format!(
            "{:#}",
            check_image(&image, &[("a", &blob), ("b", &other)]).unwrap_err()
        );
        assert!(
            err.contains("the blob of b is not in the final Image"),
            "{err}"
        );
        assert!(!err.contains("blob of a"), "{err}");
    }
}
