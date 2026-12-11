// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::config::Flavor;
use crate::device::moduleset::{
    self, ExtractOutcome, ExtractRequest, IdentityHints, OtaSourceMeta, Partition,
};
use crate::infra::error::ConfigError;
use crate::infra::home::Home;
use crate::infra::runner::Runner;

use super::{FetchedPartition, Session};

pub struct ExtractOptions<'a> {
    pub name: &'a str,
    pub device: Option<&'a str>,
    pub firmware: Option<&'a str>,
    pub flavor: Flavor,
    pub system_dlkm_release: Option<&'a str>,
    pub force: bool,
}

pub struct OtaExtraction {
    pub outcome: ExtractOutcome,
    pub fetched: Vec<FetchedPartition>,
    pub skipped: Vec<String>,
}

pub fn extract_modules(
    home: &Home,
    session: &Session<'_>,
    options: &ExtractOptions<'_>,
    runner: &mut dyn FnMut() -> Result<Runner>,
) -> Result<OtaExtraction> {
    let target = moduleset::module_set_dir(home, options.name)?;
    if target.exists() && !options.force {
        return Err(ConfigError::new(format!(
            "module set {} already exists at {}; pass --force to replace it",
            options.name,
            target.display()
        ))
        .into());
    }
    let mut wanted = Vec::new();
    let mut skipped = Vec::new();
    for partition in Partition::ALL {
        if session.manifest.partition(partition.as_str()).is_some() {
            wanted.push(partition.as_str().to_string());
        } else {
            skipped.push(partition.as_str().to_string());
            crate::infra::progress::status(
                crate::infra::progress::Verb::Skipped,
                &format!("{} (not in this OTA package)", partition.as_str()),
            );
        }
    }
    if !Partition::ALL
        .iter()
        .any(|p| p.has_modules() && wanted.iter().any(|name| name == p.as_str()))
    {
        return Err(ConfigError::new(
            "the OTA package has none of vendor_boot, vendor_dlkm and system_dlkm; there are no stock modules to extract",
        )
        .into());
    }
    let fetched = session.fetch(&wanted)?;
    let absent: Vec<Partition> = skipped
        .iter()
        .filter_map(|name| Partition::from_name(name))
        .collect();
    let inputs: Vec<String> = fetched
        .iter()
        .map(|image| format!("{}={}", image.name, image.path.display()))
        .collect();
    let outcome = moduleset::extract(
        home,
        &ExtractRequest {
            inputs: &inputs,
            name: options.name,
            device: options.device,
            firmware: options.firmware,
            flavor: options.flavor,
            system_dlkm_release: options.system_dlkm_release,
            force: options.force,
            ota: Some(OtaSourceMeta {
                url: session.info.url.clone(),
                file: session.info.file_name.clone(),
            }),
            identity: Some(IdentityHints {
                file_name_firmware: session.info.file_firmware(),
                metadata_device: session.info.device(),
                metadata_firmware: session.info.firmware(),
            }),
            absent: &absent,
        },
        runner,
    )?;
    Ok(OtaExtraction {
        outcome,
        fetched,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::bootimg::synth;
    use crate::image::compress::gzip;
    use crate::image::cpio;
    use crate::image::lz4::encode_legacy;
    use crate::ota::range::{MemorySource, RangeSource};
    use crate::ota::testutil::{Synth, SynthOp, synth_zip};
    use anyhow::bail;
    use std::cell::Cell;
    use std::fs;
    use std::path::PathBuf;

    const METADATA: &str = "post-build-incremental=OS3.0.1.0.TEST\npre-device=aurora\n";
    const URL: &str = "https://example.invalid/ota.zip";

    fn no_runner() -> Result<Runner> {
        bail!("the runner must not be needed")
    }

    fn home(name: &str) -> Home {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/ota-extract")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Home::new(dir)
    }

    fn zip() -> (Vec<u8>, String, String) {
        zip_with(b"", None)
    }

    /// An OTA package whose vendor_boot has the given DTB section, with a dtbo partition if given.
    fn zip_with(dtb: &[u8], dtbo: Option<&[u8]>) -> (Vec<u8>, String, String) {
        let boot = synth::boot_v4(&gzip(&synth::kernel_image(
            "6.1.138-android14-11-g965475777129-mi",
        )));
        let ramdisk = cpio::newc(&[
            ("lib/modules/one.ko", synth::FILE, b"ONE"),
            ("lib/modules/modules.load", synth::FILE, b"one.ko\n"),
        ]);
        let vendor_boot =
            synth::vendor_boot_v4_full(&[(1, "", encode_legacy(&ramdisk, 50))], "", dtb, "");
        let mut payload = Synth::new()
            .partition("boot", vec![SynthOp::replace(0, &boot)])
            .partition("vendor_boot", vec![SynthOp::replace(0, &vendor_boot)])
            .partition("system", vec![SynthOp::replace(0, b"abcd")]);
        if let Some(dtbo) = dtbo {
            payload = payload.partition("dtbo", vec![SynthOp::replace(0, dtbo)]);
        }
        let payload = payload.build();
        let sha =
            |name: &str| crate::source::content::hex(&sha2::Sha256::digest(&payload.images[name]));
        (
            synth_zip(&payload, METADATA, false),
            sha("boot"),
            sha("vendor_boot"),
        )
    }

    use sha2::Digest;

    fn options<'a>(name: &'a str, device: Option<&'a str>, force: bool) -> ExtractOptions<'a> {
        ExtractOptions {
            name,
            device,
            firmware: None,
            flavor: Flavor::Gki,
            system_dlkm_release: None,
            force,
        }
    }

    #[test]
    fn extracts_modules_straight_from_an_ota() {
        let (zip, boot_sha, vendor_sha) = zip();
        let home = home("ok");
        let opened = Cell::new(0);
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            opened.set(opened.get() + 1);
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        let done = extract_modules(
            &home,
            &session,
            &options("check", None, false),
            &mut no_runner,
        )
        .unwrap();
        assert_eq!(done.skipped, vec!["vendor_dlkm", "system_dlkm", "dtbo"]);
        assert_eq!(done.fetched.len(), 2);
        let meta = &done.outcome.meta;
        assert_eq!(meta.device.as_deref(), Some("aurora"));
        assert_eq!(meta.firmware.as_deref(), Some("OS3.0.1.0.TEST"));
        assert_eq!(meta.firmware_source.as_deref(), Some("ota-metadata"));
        assert_eq!(meta.kmi.as_deref(), Some("android14-6.1:11"));
        let ota = meta.ota.as_ref().unwrap();
        assert_eq!(ota.url, URL);
        assert_eq!(ota.file, "ota.zip");
        let sha = |role: &str| {
            meta.sources
                .iter()
                .find(|s| s.role == role)
                .unwrap()
                .sha256
                .clone()
                .unwrap()
        };
        assert_eq!(sha("boot"), boot_sha);
        assert_eq!(sha("vendor_boot"), vendor_sha);
        assert_eq!(meta.partitions["vendor_boot"].modules, 1);
        // an empty DTB section is no data, even though the package has no dtbo
        assert_eq!(meta.dt, None);
        let text = fs::read_to_string(done.outcome.dir.join("meta.toml")).unwrap();
        assert!(
            text.contains("[ota]") && text.contains("file = \"ota.zip\""),
            "{text}"
        );
        assert_eq!(moduleset::load(&home, "check").unwrap(), *meta);

        let done = extract_modules(
            &home,
            &session,
            &options("check", Some("mydev"), true),
            &mut no_runner,
        )
        .unwrap();
        assert_eq!(done.outcome.meta.device.as_deref(), Some("mydev"));
        assert!(done.fetched.iter().all(|f| f.reused));
        assert_eq!(opened.get(), 1);
    }

    fn tree(compatible: &str) -> Vec<u8> {
        use crate::image::fdt::synth::{Node, dtb, strings};
        dtb(&Node {
            name: "",
            props: vec![
                ("model", strings(&["Board"])),
                ("compatible", strings(&[compatible])),
            ],
            children: Vec::new(),
        })
    }

    fn dt_of(name: &str, zip: Vec<u8>) -> Option<moduleset::DtMeta> {
        let home = home(name);
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        extract_modules(&home, &session, &options(name, None, false), &mut no_runner)
            .unwrap()
            .outcome
            .meta
            .dt
    }

    #[test]
    fn an_ota_without_dtbo_gives_the_vendor_boot_compatible_strings() {
        let dt = dt_of("nodtbo", zip_with(&tree("vendor,base"), None).0).unwrap();
        assert_eq!(dt.sources, ["vendor_boot", "dtbo"]);
        assert_eq!(dt.trees.len(), 1);
        assert_eq!(dt.trees[0].model.as_deref(), Some("Board"));
        assert_eq!(dt.trees[0].compatible, ["vendor,base"]);

        let overlay = crate::image::fdt::synth::dtbo(&[tree("vendor,overlay")]);
        let dt = dt_of("withdtbo", zip_with(&tree("vendor,base"), Some(&overlay)).0).unwrap();
        assert_eq!(dt.sources, ["vendor_boot", "dtbo"]);
        let trees: Vec<(&str, usize, &str)> = dt
            .trees
            .iter()
            .map(|t| (t.source.as_str(), t.index, t.compatible[0].as_str()))
            .collect();
        assert_eq!(
            trees,
            [
                ("vendor_boot", 0, "vendor,base"),
                ("dtbo", 0, "vendor,overlay")
            ]
        );
    }

    #[test]
    fn firmware_prefers_the_xiaomi_file_name_over_the_metadata() {
        let (zip, _, _) = zip();
        let home = home("name");
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let url = "https://example.invalid/OS9/aurora-ota_full-OS9.9.9.WNACNXM-user-16.0-abc123.zip?sig=1";
        let session = Session::open(&home, url, &opener, false).unwrap();
        let done = extract_modules(
            &home,
            &session,
            &options("named", None, false),
            &mut no_runner,
        )
        .unwrap();
        let meta = &done.outcome.meta;
        assert_eq!(meta.firmware.as_deref(), Some("OS9.9.9.WNACNXM"));
        assert_eq!(meta.firmware_source.as_deref(), Some("ota-filename"));
        assert_eq!(meta.device.as_deref(), Some("aurora"));
        assert_eq!(meta.device_source.as_deref(), Some("ota-metadata"));
        let ota = meta.ota.as_ref().unwrap();
        assert_eq!(
            ota.file,
            "aurora-ota_full-OS9.9.9.WNACNXM-user-16.0-abc123.zip"
        );
        assert!(!ota.url.contains("sig="));
    }

    #[test]
    fn an_existing_module_set_is_refused_before_downloading() {
        let (zip, _, _) = zip();
        let home = home("exists");
        let opened = Cell::new(0);
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            opened.set(opened.get() + 1);
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        extract_modules(
            &home,
            &session,
            &options("dup", None, false),
            &mut no_runner,
        )
        .unwrap();
        let before = session.transferred().bytes;
        let err = extract_modules(
            &home,
            &session,
            &options("dup", None, false),
            &mut no_runner,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("--force"));
        assert_eq!(session.transferred().bytes, before);
    }

    #[test]
    fn an_ota_without_module_partitions_is_refused() {
        let payload = Synth::new()
            .partition("boot", vec![SynthOp::replace(0, b"abcd")])
            .build();
        let zip = synth_zip(&payload, METADATA, false);
        let home = home("none");
        let opener = |_: &str| -> Result<Box<dyn RangeSource>> {
            Ok(Box::new(MemorySource::new(zip.clone())))
        };
        let session = Session::open(&home, URL, &opener, false).unwrap();
        let err = extract_modules(
            &home,
            &session,
            &options("none", None, false),
            &mut no_runner,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("no stock modules"), "{err}");
    }
}
