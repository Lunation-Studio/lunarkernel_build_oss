// SPDX-License-Identifier: Apache-2.0
use anyhow::{Context as _, Result};

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output, Table};
use lunar_core::ConfigError;
use lunar_core::device::moduleset::{self};
use lunar_core::infra::report::EXIT_OK;
use lunar_core::ota;

pub(crate) fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1048576.0)
}

pub(crate) fn open_ota<'a>(
    ctx: &Context,
    _out: &Output,
    url: &str,
    refresh: bool,
    opener: ota::Opener<'a>,
) -> Result<ota::Session<'a>> {
    ctx.home.ensure()?;
    ota::Session::open(&ctx.home, url, opener, refresh)
}

pub(crate) fn transfer_row(
    table: &mut FieldBlock,
    session: &ota::Session<'_>,
    elapsed: std::time::Duration,
) {
    let stats = session.transferred();
    table.row([
        "downloaded".to_string(),
        format!(
            "{} in {} requests, {:.1} s",
            mib(stats.bytes),
            stats.requests,
            elapsed.as_secs_f64()
        ),
    ]);
}

pub(crate) fn cmd_ota_list(ctx: &Context, out: &Output, url: &str, refresh: bool) -> Result<u8> {
    let started = std::time::Instant::now();
    let session = open_ota(ctx, out, url, refresh, &ota::open_http)?;
    let partitions = session.partitions();
    let stats = session.transferred();
    let document = serde_json::json!({
        "ota": session.info,
        "block_size": session.manifest.block_size,
        "partitions": partitions,
        "transferred": stats,
        "cache_dir": session.cache_dir().display().to_string(),
    });
    out.emit(&document, || {
        let info = &session.info;
        let mut head = FieldBlock::new();
        head.row(["url".to_string(), info.url.clone()]);
        head.row(["file".to_string(), info.file_name.clone()]);
        head.row([
            "zip size".to_string(),
            format!(
                "{}{}",
                mib(info.zip_size),
                if info.zip64 { " (zip64)" } else { "" }
            ),
        ]);
        head.row(["payload".to_string(), mib(info.payload_size)]);
        for key in [
            "pre-device",
            "post-build",
            "post-build-incremental",
            "post-timestamp",
            "post-security-patch-level",
            "ota-type",
        ] {
            if let Some(value) = info.metadata.get(key) {
                head.row([key.to_string(), value.clone()]);
            }
        }
        transfer_row(&mut head, &session, started.elapsed());
        let mut table = Table::new(&[
            "PARTITION",
            "SIZE",
            "OPS",
            "DOWNLOAD",
            "CACHED",
            "OPERATIONS",
        ]);
        for partition in &partitions {
            let kinds: Vec<String> = partition
                .kinds
                .iter()
                .map(|(kind, count)| format!("{kind}:{count}"))
                .collect();
            table.row([
                partition.name.clone(),
                partition.size.map_or_else(|| "-".to_string(), mib),
                partition.operations.to_string(),
                mib(partition.download_bytes),
                if partition.cached { "yes" } else { "-" }.to_string(),
                if partition.unsupported.is_empty() {
                    kinds.join(" ")
                } else {
                    format!("incremental ({})", partition.unsupported.join(", "))
                },
            ]);
        }
        format!("{}\n{}", head.render(), table.render())
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_ota_fetch(
    ctx: &Context,
    out: &Output,
    url: &str,
    partitions: &[String],
    output: Option<&std::path::Path>,
    refresh: bool,
) -> Result<u8> {
    let started = std::time::Instant::now();
    let session = open_ota(ctx, out, url, refresh, &ota::open_http)?;
    let names: Vec<String> = if partitions.is_empty() {
        moduleset::Partition::ALL
            .iter()
            .filter(|p| **p != moduleset::Partition::Dtbo)
            .map(|p| p.as_str().to_string())
            .filter(|name| session.manifest.partition(name).is_some())
            .collect()
    } else {
        partitions.to_vec()
    };
    if names.is_empty() {
        return Err(ConfigError::new(
            "the OTA package has none of boot, vendor_boot, vendor_dlkm and system_dlkm; name the partitions to fetch",
        )
        .into());
    }
    let fetched = session.fetch(&names)?;
    let mut copies = Vec::new();
    if let Some(dir) = output {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        for image in &fetched {
            let target = dir.join(format!("{}.img", image.name));
            std::fs::copy(&image.path, &target)
                .with_context(|| format!("cannot copy to {}", target.display()))?;
            copies.push(target);
        }
    }
    let elapsed = started.elapsed();
    let document = serde_json::json!({
        "ota": session.info,
        "images": fetched,
        "copies": copies,
        "transferred": session.transferred(),
        "seconds": elapsed.as_secs_f64(),
    });
    out.emit(&document, || {
        let mut table = Table::new(&["PARTITION", "SIZE", "SHA256", "DOWNLOADED", "FILE"]);
        for image in &fetched {
            table.row([
                image.name.clone(),
                mib(image.size),
                image.sha256.clone(),
                if image.reused {
                    "cached".to_string()
                } else {
                    mib(image.download_bytes)
                },
                image.path.display().to_string(),
            ]);
        }
        let mut head = FieldBlock::new();
        transfer_row(&mut head, &session, elapsed);
        for copy in &copies {
            head.row(["copied".to_string(), copy.display().to_string()]);
        }
        format!("{}\n{}", table.render(), head.render())
    })?;
    Ok(EXIT_OK)
}
