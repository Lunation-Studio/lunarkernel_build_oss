// SPDX-License-Identifier: Apache-2.0
mod codec;
mod extract;
mod http;
pub mod metadata;
pub mod payload;
mod proto;
pub mod range;
mod restore;
mod zipdir;

#[cfg(test)]
mod testutil;

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::infra::home::Home;
use crate::source::content;
use payload::Manifest;
use range::{RangeSource, TransferStats};

pub use extract::{ExtractOptions, OtaExtraction, extract_modules};
pub use http::HttpSource;
pub use restore::MERGE_GAP;

const CACHE_VERSION: u32 = 1;
const INFO_FILE: &str = "ota.json";
const MANIFEST_FILE: &str = "manifest.bin";
const PAYLOAD_ENTRY: &str = "payload.bin";
const METADATA_ENTRY: &str = "META-INF/com/android/metadata";
const METADATA_LIMIT: u64 = 1024 * 1024;

pub type Opener<'a> = &'a dyn Fn(&str) -> Result<Box<dyn RangeSource>>;

pub fn open_http(url: &str) -> Result<Box<dyn RangeSource>> {
    Ok(Box::new(HttpSource::connect(url)?))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtaInfo {
    version: u32,
    pub url: String,
    pub file_name: String,
    pub zip_size: u64,
    pub zip64: bool,
    pub payload_offset: u64,
    pub payload_size: u64,
    pub data_start: u64,
    pub metadata: BTreeMap<String, String>,
    pub manifest_sha256: String,
}

impl OtaInfo {
    pub fn device(&self) -> Option<String> {
        metadata::device(&self.metadata)
    }

    pub fn firmware(&self) -> Option<String> {
        metadata::firmware(&self.metadata)
    }

    pub fn file_firmware(&self) -> Option<String> {
        file_version(&self.file_name)
    }
}

pub fn public_url(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    url[..end].to_string()
}

fn file_name(url: &str) -> String {
    public_url(url)
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("ota.zip")
        .to_string()
}

pub fn file_version(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".zip").unwrap_or(file_name);
    let (_, rest) = stem.split_once("-ota_full-")?;
    let (version, _) = rest.split_once("-user-")?;
    let valid = !version.is_empty()
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'));
    valid.then(|| version.to_string())
}

pub fn cache_dir(home: &Home, url: &str) -> Result<PathBuf> {
    let digest = content::hex(&Sha256::digest(url.as_bytes()));
    home.join(format!("cache/ota/{}", &digest[..16]))
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionSummary {
    pub name: String,
    pub size: Option<u64>,
    pub operations: usize,
    pub kinds: BTreeMap<String, usize>,
    pub data_bytes: u64,
    pub download_bytes: u64,
    pub sha256: String,
    pub unsupported: Vec<String>,
    pub cached: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedPartition {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    pub reused: bool,
    pub download_bytes: u64,
}

pub struct Session<'a> {
    url: String,
    dir: PathBuf,
    opener: Opener<'a>,
    source: OnceCell<Box<dyn RangeSource>>,
    pub info: OtaInfo,
    pub manifest: Manifest,
}

impl<'a> Session<'a> {
    pub fn open(home: &Home, url: &str, opener: Opener<'a>, refresh: bool) -> Result<Self> {
        let dir = cache_dir(home, url)?;
        let mut session = Self {
            url: url.to_string(),
            dir,
            opener,
            source: OnceCell::new(),
            info: OtaInfo {
                version: CACHE_VERSION,
                url: public_url(url),
                file_name: file_name(url),
                zip_size: 0,
                zip64: false,
                payload_offset: 0,
                payload_size: 0,
                data_start: 0,
                metadata: BTreeMap::new(),
                manifest_sha256: String::new(),
            },
            manifest: Manifest {
                block_size: 0,
                minor_version: 0,
                partial_update: false,
                max_timestamp: None,
                security_patch_level: None,
                partitions: Vec::new(),
            },
        };
        if !refresh && let Some((info, manifest)) = session.load_cached() {
            crate::infra::progress::note(&format!(
                "using the cached description of {} ({})",
                info.file_name,
                session.dir.display()
            ));
            session.info = info;
            session.manifest = manifest;
            return Ok(session);
        }
        crate::infra::progress::detail(&format!(
            "reading the OTA package structure of {}",
            public_url(url)
        ));
        crate::infra::progress::step(
            crate::infra::progress::Verb::Fetching,
            &format!("OTA package structure of {}", public_url(url)),
            |_| session.read_remote(),
        )?;
        Ok(session)
    }

    fn load_cached(&self) -> Option<(OtaInfo, Manifest)> {
        let info: OtaInfo =
            serde_json::from_slice(&fs::read(self.dir.join(INFO_FILE)).ok()?).ok()?;
        let bytes = fs::read(self.dir.join(MANIFEST_FILE)).ok()?;
        if info.version != CACHE_VERSION
            || info.manifest_sha256 != content::hex(&Sha256::digest(&bytes))
            || info.url != public_url(&self.url)
        {
            return None;
        }
        Some((info, payload::parse_manifest(&bytes).ok()?))
    }

    fn read_remote(&mut self) -> Result<()> {
        let source = self.source()?;
        let directory = zipdir::read_directory(source)
            .with_context(|| format!("{} is not a readable zip archive", self.info.file_name))?;
        let entry = directory.find(PAYLOAD_ENTRY).with_context(|| {
            format!(
                "{} has no {PAYLOAD_ENTRY}: it is not an A/B full OTA package",
                self.info.file_name
            )
        })?;
        if entry.method != zipdir::METHOD_STORED {
            bail!(
                "{PAYLOAD_ENTRY} is compressed inside the zip; only stored payloads can be read in parts"
            );
        }
        let payload_offset = zipdir::data_start(source, entry)?;
        let metadata = match directory.find(METADATA_ENTRY) {
            Some(entry) => metadata::parse(&String::from_utf8_lossy(&zipdir::read_entry(
                source,
                entry,
                METADATA_LIMIT,
            )?)),
            None => BTreeMap::new(),
        };
        let payload = payload::read_payload(source, payload_offset, entry.size)?;
        if payload.manifest.minor_version != 0 {
            bail!(
                "the payload has minor version {}: this is an incremental OTA, only full OTA packages are supported",
                payload.manifest.minor_version
            );
        }
        self.info.zip_size = source.size();
        self.info.zip64 = directory.zip64;
        self.info.payload_offset = payload_offset;
        self.info.payload_size = entry.size;
        self.info.data_start = payload.header.data_start();
        self.info.metadata = metadata;
        self.info.manifest_sha256 = content::hex(&Sha256::digest(&payload.manifest_bytes));
        self.manifest = payload.manifest;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        fs::write(self.dir.join(MANIFEST_FILE), &payload.manifest_bytes)?;
        fs::write(
            self.dir.join(INFO_FILE),
            serde_json::to_vec_pretty(&self.info).context("cannot render ota.json")?,
        )?;
        Ok(())
    }

    fn source(&self) -> Result<&dyn RangeSource> {
        if self.source.get().is_none() {
            let source = (self.opener)(&self.url)?;
            let _ = self.source.set(source);
        }
        Ok(self.source.get().expect("source was just opened").as_ref())
    }

    pub fn transferred(&self) -> TransferStats {
        self.source
            .get()
            .map(|source| source.stats())
            .unwrap_or_default()
    }

    pub fn cache_dir(&self) -> &Path {
        &self.dir
    }

    pub fn image_path(&self, partition: &str) -> PathBuf {
        self.dir.join(format!("{partition}.img"))
    }

    fn layout(&self) -> restore::Layout {
        restore::Layout {
            payload_offset: self.info.payload_offset,
            tuning: restore::Tuning::default(),
            data_start: self.info.data_start,
            payload_size: self.info.payload_size,
        }
    }

    fn cached_image(&self, plan: &restore::Plan<'_>) -> Result<Option<String>> {
        let path = self.image_path(&plan.partition.name);
        match fs::metadata(&path) {
            Ok(meta) if meta.len() == plan.size => {
                let sha256 = restore::sha256_file(&path)?;
                Ok((sha256 == content::hex(&plan.hash)).then_some(sha256))
            }
            _ => Ok(None),
        }
    }

    pub fn partitions(&self) -> Vec<PartitionSummary> {
        self.manifest
            .partitions
            .iter()
            .map(|partition| {
                let mut kinds = BTreeMap::new();
                for op in &partition.operations {
                    let name = op.kind().map_or_else(
                        || payload::raw_op_name(op.raw_type),
                        |k| k.as_str().to_string(),
                    );
                    *kinds.entry(name).or_insert(0) += 1;
                }
                let unsupported = partition.unsupported_operations();
                let cached = restore::plan(&self.manifest, partition, self.layout())
                    .ok()
                    .and_then(|plan| self.cached_image(&plan).ok().flatten())
                    .is_some();
                PartitionSummary {
                    name: partition.name.clone(),
                    size: partition.size,
                    operations: partition.operations.len(),
                    kinds,
                    data_bytes: partition.data_bytes(),
                    download_bytes: if unsupported.is_empty() {
                        restore::download_estimate(partition)
                    } else {
                        partition.data_bytes()
                    },
                    sha256: content::hex(&partition.hash),
                    unsupported,
                    cached,
                }
            })
            .collect()
    }

    pub fn fetch(&self, names: &[String]) -> Result<Vec<FetchedPartition>> {
        let mut plans = Vec::new();
        for name in names {
            let partition = self.manifest.partition(name).with_context(|| {
                format!(
                    "{} has no partition {name}; it has: {}",
                    self.info.file_name,
                    self.manifest
                        .partitions
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            plans.push(restore::plan(&self.manifest, partition, self.layout())?);
        }
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let mut fetched = Vec::new();
        for plan in plans {
            let name = plan.partition.name.clone();
            let path = self.image_path(&name);
            if let Some(sha256) = self.cached_image(&plan)? {
                crate::infra::progress::status(
                    crate::infra::progress::Verb::Skipped,
                    &format!("{name} image (verified cache)"),
                );
                fetched.push(FetchedPartition {
                    name,
                    path,
                    size: plan.size,
                    sha256,
                    reused: true,
                    download_bytes: 0,
                });
                continue;
            }
            crate::infra::progress::detail(&format!(
                "{name}: downloading {:.1} MiB for a {:.1} MiB image",
                restore::download_estimate(plan.partition) as f64 / 1048576.0,
                plan.size as f64 / 1048576.0
            ));
            let part = self.dir.join(format!("{name}.img.part"));
            let before = self.transferred().bytes;
            let restored = restore::restore(
                self.source()?,
                self.layout(),
                self.manifest.block_size,
                &plan,
                &part,
            )?;
            fs::rename(&part, &path)
                .with_context(|| format!("cannot move {} to {}", part.display(), path.display()))?;
            crate::infra::progress::detail(&format!("{name}: verified sha256 {}", restored.sha256));
            fetched.push(FetchedPartition {
                name,
                path,
                size: plan.size,
                sha256: restored.sha256,
                reused: false,
                download_bytes: self.transferred().bytes - before,
            });
        }
        Ok(fetched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::range::MemorySource;
    use crate::ota::testutil::{Synth, SynthOp, SynthPayload, TestServer, synth_zip};
    use std::cell::Cell;

    const METADATA: &str = "post-build=Xiaomi/aurora_cn/aurora:16/ID/OS3.0.1.0.TEST:user/release-keys\npost-build-incremental=OS3.0.1.0.TEST\npre-device=aurora\n";
    const URL: &str = "https://example.invalid/dir/aurora-ota_full-OS3.zip?token=secret";

    fn scratch(name: &str) -> Home {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/ota-session")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Home::new(dir)
    }

    fn payload() -> SynthPayload {
        Synth::new()
            .gap(64)
            .partition(
                "boot",
                vec![SynthOp::replace(0, b"BOOTBOOT"), SynthOp::xz(2)],
            )
            .partition(
                "vendor_dlkm",
                vec![SynthOp::bz(0), SynthOp::zero(373, 3), SynthOp::zstd(400)],
            )
            .partition(
                "system",
                vec![SynthOp::replace(0, b"abcd"), SynthOp::raw(4, 1, 1)],
            )
            .build()
    }

    #[test]
    fn lists_fetches_and_reuses_the_cache() {
        let payload = payload();
        let zip = synth_zip(&payload, METADATA, false);
        let home = scratch("cache");
        let opened = Cell::new(0);
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            opened.set(opened.get() + 1);
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        assert_eq!(opened.get(), 1);
        assert_eq!(
            session.info.url,
            "https://example.invalid/dir/aurora-ota_full-OS3.zip"
        );
        assert_eq!(session.info.file_name, "aurora-ota_full-OS3.zip");
        assert_eq!(session.info.device().as_deref(), Some("aurora"));
        assert_eq!(session.info.firmware().as_deref(), Some("OS3.0.1.0.TEST"));
        assert!(!session.info.zip64);
        let listing = session.partitions();
        assert_eq!(listing.len(), 3);
        let system = listing.iter().find(|p| p.name == "system").unwrap();
        assert_eq!(system.unsupported, vec!["SOURCE_COPY"]);
        let dlkm = listing.iter().find(|p| p.name == "vendor_dlkm").unwrap();
        assert_eq!(dlkm.kinds["bz"], 1);
        assert_eq!(dlkm.kinds["zero"], 1);
        assert_eq!(dlkm.size, Some(payload.images["vendor_dlkm"].len() as u64));
        assert!(!dlkm.cached);

        let names = vec!["boot".to_string(), "vendor_dlkm".to_string()];
        let fetched = session.fetch(&names).unwrap();
        assert_eq!(fetched.len(), 2);
        for image in &fetched {
            assert_eq!(fs::read(&image.path).unwrap(), payload.images[&image.name]);
            assert!(!image.reused);
            assert!(image.download_bytes > 0);
        }
        assert!(session.transferred().requests >= 3);
        assert!(
            session
                .partitions()
                .iter()
                .find(|p| p.name == "boot")
                .unwrap()
                .cached
        );
        assert!(!session.cache_dir().join("boot.img.part").exists());

        let second = Session::open(&home, URL, &opener, false).unwrap();
        let again = second.fetch(&names).unwrap();
        assert_eq!(opened.get(), 1, "the second run must not touch the network");
        assert!(
            again
                .iter()
                .all(|image| image.reused && image.download_bytes == 0)
        );

        fs::write(second.image_path("boot"), b"damaged").unwrap();
        let repaired = second.fetch(&names).unwrap();
        assert!(!repaired[0].reused);
        assert!(repaired[1].reused);
        assert_eq!(opened.get(), 2);
        assert_eq!(fs::read(&repaired[0].path).unwrap(), payload.images["boot"]);

        Session::open(&home, URL, &opener, true).unwrap();
        assert_eq!(opened.get(), 3);
    }

    #[test]
    fn errors_name_the_problem() {
        let payload = payload();
        let zip = synth_zip(&payload, METADATA, true);
        let home = scratch("errors");
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        assert!(session.info.zip64);
        let err = session
            .fetch(&["modem".to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no partition modem") && err.contains("vendor_dlkm"),
            "{err}"
        );
        let err = session
            .fetch(&["system".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("incremental OTA"), "{err}");

        let mut plain = testutil::ZipBuilder::new();
        plain.stored("README", b"hello");
        let bytes = plain.finish();
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(bytes.clone())))
        };
        let err = Session::open(&scratch("nopayload"), URL, &opener, false)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("no payload.bin"), "{err}");

        let incremental = Synth::new()
            .minor(7)
            .partition("boot", vec![SynthOp::replace(0, b"abcd")])
            .build();
        let bytes = synth_zip(&incremental, METADATA, false);
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(bytes.clone())))
        };
        let err = Session::open(&scratch("incremental"), URL, &opener, false)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("incremental OTA"), "{err}");

        let mut compressed = testutil::ZipBuilder::new();
        compressed.deflated("payload.bin", payload.bytes.clone());
        let bytes = compressed.finish();
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(bytes.clone())))
        };
        let err = Session::open(&scratch("deflated"), URL, &opener, false)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("compressed inside the zip"), "{err}");
    }

    #[test]
    fn works_over_http_with_a_cut_connection() {
        let payload = payload();
        let zip = synth_zip(&payload, METADATA, false);
        let server = TestServer::start(zip);
        let home = scratch("http");
        let opener = |url: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(HttpSource::connect_with(
                url,
                std::time::Duration::from_millis(1),
            )?))
        };
        let url = server.url("/redirect");
        let session = Session::open(&home, &url, &opener, false).unwrap();
        server.cut_next(1);
        let fetched = session.fetch(&["vendor_dlkm".to_string()]).unwrap();
        assert_eq!(
            fs::read(&fetched[0].path).unwrap(),
            payload.images["vendor_dlkm"]
        );
    }

    #[test]
    fn versions_come_out_of_xiaomi_file_names() {
        assert_eq!(
            file_version("aurora-ota_full-OS3.0.300.3.WNACNXM-user-16.0-b36968ca8b.zip").as_deref(),
            Some("OS3.0.300.3.WNACNXM")
        );
        assert_eq!(
            file_version("popsicle-ota_full-OS4.0.0.44.XPBCNXM-user-17.0-780e56b409.zip")
                .as_deref(),
            Some("OS4.0.0.44.XPBCNXM")
        );
        for name in [
            "ota.zip",
            "miui_AURORA_OS3.zip",
            "a-ota_full--user-16.0-x.zip",
            "a-ota_full-OS3-16.0-x.zip",
            "a-ota_full-bad version-user-1.zip",
        ] {
            assert_eq!(file_version(name), None, "{name}");
        }
    }

    #[test]
    fn cache_keys_depend_on_the_whole_url() {
        let home = Home::new("/nonexistent-lunar-home");
        let a = cache_dir(&home, "https://x/a.zip").unwrap();
        let b = cache_dir(&home, "https://x/a.zip?t=1").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent().unwrap(), home.root().join("cache/ota"));
        assert_eq!(a.file_name().unwrap().len(), 16);
        assert_eq!(public_url("https://x/a.zip?t=1#f"), "https://x/a.zip");
    }
}
