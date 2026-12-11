// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::RunnerArg;
use crate::commands::common::{Context, mb};
use crate::commands::ota::{open_ota, transfer_row};
use crate::output::{FieldBlock, Output, Table, dash};
use lunar_core::config::lock::Lock;
use lunar_core::device::moduleset::{self, ExtractRequest, ModuleSetMeta};
use lunar_core::device::{data, modarchive};
use lunar_core::infra::error::ConfigError;
use lunar_core::infra::report::{EXIT_OK, EXIT_VERIFY};
use lunar_core::kmi::kocompare::{
    self, Access, AccessKind, CompareOptions, CompareReport, ExportClass, Provider,
};
use lunar_core::ota;

fn with_source(value: Option<&str>, source: Option<&str>) -> String {
    match (value, source) {
        (Some(value), Some(source)) => format!("{value} (from {source})"),
        (value, _) => dash(value),
    }
}

fn module_set_rows(table: &mut FieldBlock, meta: &ModuleSetMeta) {
    table.row(["name".to_string(), meta.name.clone()]);
    table.row([
        "device".to_string(),
        with_source(meta.device.as_deref(), meta.device_source.as_deref()),
    ]);
    table.row([
        "firmware".to_string(),
        with_source(meta.firmware.as_deref(), meta.firmware_source.as_deref()),
    ]);
    table.row(["flavor".to_string(), meta.flavor.clone()]);
    table.row(["kernel".to_string(), dash(meta.kernel_release.as_deref())]);
    table.row(["kmi".to_string(), dash(meta.kmi.as_deref())]);
    if let Some(stock) = &meta.stock_kernel {
        table.row(["banner".to_string(), dash(stock.banner.as_deref())]);
        table.row([
            "stock config".to_string(),
            stock.config_options.map_or_else(
                || "-".to_string(),
                |count| format!("{} ({count} options)", moduleset::STOCK_CONFIG_FILE),
            ),
        ]);
    }
    if let Some(fingerprint) = &meta.fingerprint {
        table.row([
            "fingerprint".to_string(),
            with_source(Some(fingerprint), meta.fingerprint_source.as_deref()),
        ]);
    }
    if let Some(boot) = &meta.boot {
        table.row(["cmdline".to_string(), dash(boot.cmdline.as_deref())]);
        table.row([
            "bootconfig".to_string(),
            boot.bootconfig
                .as_ref()
                .map_or_else(|| "-".to_string(), |lines| format!("{} lines", lines.len())),
        ]);
    }
    if let Some(dt) = &meta.dt {
        let count = |source: &str| dt.trees.iter().filter(|t| t.source == source).count();
        table.row([
            "dt trees".to_string(),
            format!(
                "{} vendor_boot, {} dtbo (complete: {})",
                count("vendor_boot"),
                count("dtbo"),
                dt.sources.join(", ")
            ),
        ]);
    }
    table.row(["extracted".to_string(), meta.extracted_at.clone()]);
    table.row(["tool".to_string(), format!("lunar {}", meta.tool_version)]);
    if let Some(ota) = &meta.ota {
        table.row(["ota file".to_string(), ota.file.clone()]);
        table.row(["ota url".to_string(), ota.url.clone()]);
    }
}

fn module_set_text(meta: &ModuleSetMeta, table: FieldBlock) -> String {
    let mut text = table.render();
    text.push('\n');
    if !meta.qemu_skip.is_empty() {
        let mut skips = Table::new(&["QEMU SKIP", "REASON"]);
        for skip in &meta.qemu_skip {
            skips.row([skip.module.clone(), skip.reason.clone()]);
        }
        text.push_str(&skips.render());
        text.push('\n');
    }
    let mut sources = Table::new(&["SOURCE", "KIND", "FILE", "SHA256"]);
    for source in &meta.sources {
        sources.row([
            source.role.clone(),
            source.kind.clone(),
            source.file.clone(),
            source
                .sha256
                .as_deref()
                .map_or_else(|| "-".to_string(), |s| s[..16].to_string()),
        ]);
    }
    text.push_str(&sources.render());
    text.push('\n');
    let mut partitions = Table::new(&[
        "PARTITION",
        "MODULES",
        "LOAD LINES",
        "RELEASE",
        "OTHER RELEASES",
        "FLATTEN",
    ]);
    for (name, partition) in &meta.partitions {
        partitions.row([
            name.clone(),
            partition.modules.to_string(),
            partition.load_lines.to_string(),
            dash(partition.release.as_deref()),
            if partition.other_releases.is_empty() {
                "-".to_string()
            } else {
                partition.other_releases.join(", ")
            },
            partition
                .flatten_modules
                .map_or_else(|| "-".to_string(), |n| n.to_string()),
        ]);
    }
    text.push_str(&partitions.render());
    text
}

/// The version of the `modules extract --json` document, from firmware
/// images and from an OTA package alike.
const MODULES_EXTRACT_SCHEMA_VERSION: u32 = 1;

pub(crate) fn cmd_modules_extract(
    ctx: &Context,
    out: &Output,
    choice: Option<RunnerArg>,
    request: &ExtractRequest,
) -> Result<u8> {
    ctx.home.ensure()?;
    let outcome = moduleset::extract(&ctx.home, request, &mut || ctx.runner(choice))?;
    let document = serde_json::json!({
        "schema_version": MODULES_EXTRACT_SCHEMA_VERSION,
        "dir": outcome.dir.display().to_string(),
        "runner": outcome.runner,
        "boot": outcome.boot,
        "module_set": outcome.meta,
        "warnings": outcome.warnings,
    });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["directory".to_string(), outcome.dir.display().to_string()]);
        module_set_rows(&mut table, &outcome.meta);
        module_set_text(&outcome.meta, table)
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_modules_extract_ota(
    ctx: &Context,
    out: &Output,
    choice: Option<RunnerArg>,
    url: &str,
    refresh: bool,
    options: &ota::ExtractOptions<'_>,
) -> Result<u8> {
    let started = std::time::Instant::now();
    let session = open_ota(ctx, out, url, refresh, &ota::open_http)?;
    let extraction =
        ota::extract_modules(&ctx.home, &session, options, &mut || ctx.runner(choice))?;
    let outcome = &extraction.outcome;
    let document = serde_json::json!({
        "schema_version": MODULES_EXTRACT_SCHEMA_VERSION,
        "dir": outcome.dir.display().to_string(),
        "runner": outcome.runner,
        "boot": outcome.boot,
        "module_set": outcome.meta,
        "warnings": outcome.warnings,
        "images": extraction.fetched,
        "skipped": extraction.skipped,
        "transferred": session.transferred(),
    });
    out.emit(&document, || {
        let mut table = FieldBlock::new();
        table.row(["directory".to_string(), outcome.dir.display().to_string()]);
        module_set_rows(&mut table, &outcome.meta);
        if !extraction.skipped.is_empty() {
            table.row(["not in the OTA".to_string(), extraction.skipped.join(", ")]);
        }
        transfer_row(&mut table, &session, started.elapsed());
        module_set_text(&outcome.meta, table)
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_modules_list(ctx: &Context, out: &Output) -> Result<u8> {
    let sets = moduleset::list(&ctx.home)?;
    out.emit(&serde_json::json!({ "module_sets": sets }), || {
        let mut table = Table::new(&["NAME", "DEVICE", "FIRMWARE", "FLAVOR", "KMI", "MODULES"]);
        for meta in &sets {
            table.row([
                meta.name.clone(),
                dash(meta.device.as_deref()),
                dash(meta.firmware.as_deref()),
                meta.flavor.clone(),
                dash(meta.kmi.as_deref()),
                meta.module_count().to_string(),
            ]);
        }
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_modules_pack(
    ctx: &Context,
    out: &Output,
    name: &str,
    output: Option<&std::path::Path>,
) -> Result<u8> {
    let default = PathBuf::from(format!("{name}{}", modarchive::ARCHIVE_SUFFIX));
    let outcome = modarchive::pack(&ctx.home, name, output.unwrap_or(&default))?;
    out.emit(&outcome, || {
        let mut table = FieldBlock::new();
        table.row(["module set".to_string(), outcome.module_set.clone()]);
        table.row(["archive".to_string(), outcome.path.display().to_string()]);
        table.row(["sha256".to_string(), outcome.sha256.clone()]);
        table.row([
            "size".to_string(),
            format!(
                "{} bytes ({} MB), {} files, {} MB unpacked",
                outcome.size,
                mb(outcome.size),
                outcome.files,
                mb(outcome.uncompressed_bytes)
            ),
        ]);
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_modules_import(
    ctx: &Context,
    out: &Output,
    archive: &std::path::Path,
    sha256: Option<&str>,
    force: bool,
) -> Result<u8> {
    ctx.home.ensure()?;
    let outcome = modarchive::import(&ctx.home, archive, sha256, force)?;
    out.emit(&outcome, || {
        let mut table = FieldBlock::new();
        table.row(["module set".to_string(), outcome.module_set.clone()]);
        table.row(["directory".to_string(), outcome.dir.display().to_string()]);
        table.row(["archive sha256".to_string(), outcome.archive_sha256.clone()]);
        table.row([
            "unpacked".to_string(),
            format!(
                "{} files, {} MB, every file matches meta.toml",
                outcome.files,
                mb(outcome.bytes)
            ),
        ]);
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_modules_show(ctx: &Context, out: &Output, name: &str) -> Result<u8> {
    let meta = moduleset::load(&ctx.home, name)?;
    out.emit(&meta, || {
        let mut table = FieldBlock::new();
        table.row([
            "directory".to_string(),
            moduleset::module_set_dir(&ctx.home, name)
                .map_or_else(|_| "-".to_string(), |dir| dir.display().to_string()),
        ]);
        module_set_rows(&mut table, &meta);
        module_set_text(&meta, table)
    })?;
    Ok(EXIT_OK)
}

pub(crate) enum SkipChange<'a> {
    None,
    Add(&'a str, &'a str),
    Remove(&'a str),
}

pub(crate) fn cmd_modules_qemu_skip(
    ctx: &Context,
    out: &Output,
    name: &str,
    change: SkipChange<'_>,
) -> Result<u8> {
    let lock = Lock::load(&ctx.project.root)?;
    let catalog = data::Catalog::load(&ctx.home, &ctx.project.config.device_data, &lock)?;
    // A module set of a device data repository, installed or not: its
    // entries are those of the repository's meta.toml, edited there.
    let from = catalog
        .find(name)
        .map(|(repo, entry)| (repo.normalized.clone(), entry.meta_path()));
    if let (Some((url, file)), SkipChange::Add(..) | SkipChange::Remove(_)) = (&from, &change) {
        return Err(ConfigError::new(format!(
            "module set {name} comes from device data repository {url}; its qemu_skip entries are in {file} there"
        ))
        .with_code("moduleset.data_repo")
        .with_at(format!("{url}: {file}"))
        .with_hint(format!(
            "edit qemu_skip in {file} of {url}, commit it and run `lunar devices lock`"
        ))
        .with_next("lunar devices show")
        .into());
    }
    let mut meta = match catalog.find(name) {
        Some((_, entry)) => entry.meta.clone(),
        None => moduleset::load(&ctx.home, name)?,
    };
    match change {
        SkipChange::None => {}
        SkipChange::Add(module, reason) => {
            meta.add_qemu_skip(module, reason)
                .map_err(|err| ConfigError::new(format!("{err:#}")))?;
            moduleset::save_meta(&ctx.home, &meta)?;
        }
        SkipChange::Remove(module) => {
            if !meta.remove_qemu_skip(module) {
                return Err(ConfigError::new(format!(
                    "module set {name} has no qemu_skip entry for {module}"
                ))
                .into());
            }
            moduleset::save_meta(&ctx.home, &meta)?;
        }
    }
    out.emit(
        &serde_json::json!({
            "module_set": name,
            "qemu_skip": meta.qemu_skip,
            "from": from.as_ref().map(|(url, file)| format!("{url}: {file}")),
        }),
        || {
            let origin = from.as_ref().map_or(String::new(), |(url, file)| {
                format!(" (from {file} of {url})")
            });
            if meta.qemu_skip.is_empty() {
                return format!("{name}: no qemu_skip entries{origin}\n");
            }
            let mut table = Table::new(&["MODULE", "REASON", "REVIEWED"]);
            for skip in &meta.qemu_skip {
                table.row([
                    skip.module.clone(),
                    skip.reason.clone(),
                    skip.reviewed.clone().unwrap_or_else(|| "-".to_string()),
                ]);
            }
            let mut text = table.render();
            if !origin.is_empty() {
                text.push_str(&format!("entries{origin}\n"));
            }
            text
        },
    )?;
    Ok(EXIT_OK)
}

pub(crate) fn parse_vendor_base(value: &str) -> Result<u64, String> {
    let parsed = match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => value.parse(),
    };
    parsed.map_err(|_| "expected a hexadecimal (0x...) or decimal offset".into())
}

pub(crate) fn cmd_modules_compare(out: &Output, options: &CompareOptions<'_>) -> Result<u8> {
    let report = kocompare::compare(options)?;
    out.emit(&report, || compare_text(&report))?;
    Ok(if report.passed() {
        EXIT_OK
    } else {
        EXIT_VERIFY
    })
}

pub(crate) fn cmd_modules_compare_functions(
    out: &Output,
    ours: &Path,
    stock: &Path,
    all: bool,
) -> Result<u8> {
    use lunar_core::kmi::funcdiff::{self, FunctionStatus};
    let report = funcdiff::compare_functions(ours, stock)?;
    out.emit(&report, || {
        let s = &report.summary;
        let pct = if s.stock_bytes == 0 {
            0.0
        } else {
            s.identical_stock_bytes as f64 * 100.0 / s.stock_bytes as f64
        };
        let mut text = format!(
            "stock functions {}: identical {}, differs {}, missing in ours {}; only in ours {}\nidentical stock bytes {}/{} ({pct:.1}%)\n\n",
            s.stock_functions, s.identical, s.differs, s.missing_in_ours, s.only_in_ours,
            s.identical_stock_bytes, s.stock_bytes
        );
        let mut table = Table::new(&["STATUS", "FUNCTION", "STOCK", "OURS", "UNMATCHED S/O", "FIRST DIFF"]);
        for f in &report.functions {
            if f.status == FunctionStatus::Identical && !all {
                continue;
            }
            let status = match f.status {
                FunctionStatus::Identical => "same",
                FunctionStatus::Differs => "differs",
                FunctionStatus::MissingInOurs => "missing",
                FunctionStatus::OnlyInOurs => "extra",
            };
            let loc = |sec: &Option<String>, size: Option<u64>| match (sec, size) {
                (Some(sec), Some(size)) => format!("{sec}:{size}"),
                _ => "-".into(),
            };
            table.row([
                status.to_string(),
                f.name.clone(),
                loc(&f.stock_section, f.stock_size),
                loc(&f.ours_section, f.ours_size),
                match (f.stock_unmatched, f.ours_unmatched) {
                    (Some(a), Some(b)) if f.approximate => format!("<={a}/<={b}"),
                    (Some(a), Some(b)) => format!("{a}/{b}"),
                    _ => "-".into(),
                },
                f.first_difference.map_or("-".into(), |o| format!("+{o:#x}")),
            ]);
        }
        text.push_str(&table.render());
        text
    })?;
    Ok(EXIT_OK)
}

fn object_label(value: &str) -> String {
    let path = Path::new(value);
    if value.starts_with("symvers:") {
        return value.into();
    }
    path.parent()
        .and_then(Path::file_name)
        .zip(path.file_name())
        .map_or_else(
            || value.to_string(),
            |(dir, file)| format!("{}/{}", dir.to_string_lossy(), file.to_string_lossy()),
        )
}

fn class_text(class: ExportClass) -> &'static str {
    match class {
        ExportClass::Normal => "normal",
        ExportClass::Gpl => "gpl",
        ExportClass::Unknown => "unknown",
    }
}

fn provider_text(providers: &[Provider]) -> String {
    if providers.is_empty() {
        return "MISSING".into();
    }
    providers
        .iter()
        .map(|p| {
            format!(
                "{}={} ({})",
                object_label(&p.object),
                p.crc.as_deref().unwrap_or("UNKNOWN"),
                class_text(p.class)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn hash_text(hash: Option<u32>) -> String {
    hash.map_or_else(|| "-".into(), |h| format!("0x{h:08x}"))
}

fn hashes_text(hashes: &BTreeMap<u32, usize>) -> String {
    if hashes.is_empty() {
        return "-".into();
    }
    hashes
        .iter()
        .map(|(h, count)| format!("0x{h:08x} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn accesses_text(accesses: &BTreeSet<Access>) -> String {
    if accesses.is_empty() {
        return "-".into();
    }
    accesses
        .iter()
        .map(|a| {
            let offset = if a.offset < 0 {
                format!("-{:#x}", a.offset.unsigned_abs())
            } else {
                format!("{:#x}", a.offset)
            };
            format!(
                "{offset}/{}:{}",
                a.width,
                match a.kind {
                    AccessKind::Load => "load",
                    AccessKind::Store => "store",
                }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn compare_text(report: &CompareReport) -> String {
    let mut text = format!(
        "crc: {} mismatches, kcfi: {} mismatches, layout: {} differences (heuristic)\n",
        report.summary.crc_mismatches,
        report.summary.kcfi_mismatches,
        report.summary.layout_differences
    );
    text.push_str("\nReport 1: CRCs (both directions)\n\n1a. Replacement exports\n");
    let mut table = Table::new(&["STOCK", "SYMBOL", "CRC", "CLASS", "OURS", "RESULT"]);
    for check in &report.crc.exports {
        table.row([
            object_label(&check.stock),
            check.symbol.clone(),
            dash(check.stock_crc.as_deref()),
            class_text(check.stock_class).into(),
            provider_text(&check.ours),
            if check.issues.is_empty() {
                "ok".into()
            } else {
                check.issues.join(", ")
            },
        ]);
    }
    text.push_str(&table.render());
    let mut table = Table::new(&["EXTRA EXPORT (informational)", "OURS"]);
    for export in &report.crc.extra_exports {
        table.row([export.symbol.clone(), provider_text(&export.providers)]);
    }
    text.push_str(&table.render());
    text.push_str("\n1b. Stock consumer imports from replacements\n");
    let mut table = Table::new(&["CONSUMER", "SYMBOL", "RECORDED", "OURS", "RESULT"]);
    for check in &report.crc.consumer_imports {
        table.row([
            object_label(&check.module),
            check.symbol.clone(),
            check.recorded.clone(),
            provider_text(&check.providers),
            if check.satisfied == Some(true) {
                "ok"
            } else {
                "MISMATCH"
            }
            .into(),
        ]);
    }
    text.push_str(&table.render());
    let mut table = Table::new(&["CONSUMER", "IMPORTS FROM REPLACED", "LOADS ON OURS"]);
    for consumer in &report.crc.consumers {
        table.row([
            object_label(&consumer.module),
            consumer.imports_from_replaced.to_string(),
            if consumer.loads_on_ours { "yes" } else { "no" }.into(),
        ]);
    }
    text.push_str(&table.render());
    text.push_str("\n1c. Our imports\n");
    let mut table = Table::new(&["OURS", "SYMBOL", "RECORDED", "PROVIDER", "RESULT"]);
    for check in &report.crc.our_imports {
        table.row([
            object_label(&check.module),
            check.symbol.clone(),
            check.recorded.clone(),
            provider_text(&check.providers),
            match check.satisfied {
                Some(true) => "ok",
                Some(false) => "MISMATCH",
                None => "unresolved (informational)",
            }
            .into(),
        ]);
    }
    text.push_str(&table.render());
    text.push_str("\nUnresolved imports (informational)\n");
    let mut table = Table::new(&["OURS", "SYMBOL", "RECORDED"]);
    for check in &report.crc.unresolved_imports {
        table.row([
            object_label(&check.module),
            check.symbol.clone(),
            check.recorded.clone(),
        ]);
    }
    text.push_str(&table.render());
    text.push_str("\nReport 2: kCFI type hashes\n\n2a. Function prefixes\n");
    let mut table = Table::new(&[
        "STOCK",
        "FUNCTION",
        "STOCK HASH",
        "OUR DEFINITIONS (section+offset=hash)",
        "RESULT",
    ]);
    for check in &report.kcfi.prefixes {
        table.row([
            object_label(&check.stock.object),
            check.stock.name.clone(),
            hash_text(check.stock.prefix_hash),
            check
                .ours
                .iter()
                .map(|f| {
                    format!(
                        "{}:{}+{:#x}={}",
                        object_label(&f.object),
                        f.section,
                        f.offset,
                        hash_text(f.prefix_hash)
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
            if !check.issues.is_empty() {
                check.issues.join(", ")
            } else if check.stock.prefix_hash.is_none()
                || check.ours.iter().all(|f| f.prefix_hash.is_none())
            {
                "skipped".into()
            } else {
                "ok".into()
            },
        ]);
    }
    text.push_str(&table.render());
    text.push_str("\n2b. Indirect call sites (offset from function entry)\n");
    let mut table = Table::new(&["ROLE", "OBJECT", "FUNCTION", "CALL OFFSET", "EXPECTED HASH"]);
    for (role, calls) in [
        ("stock", &report.kcfi.stock_calls),
        ("ours", &report.kcfi.our_calls),
    ] {
        for function in calls {
            for site in &function.sites {
                table.row([
                    role.into(),
                    object_label(&function.function.object),
                    function.function.name.clone(),
                    format!("{:#x}", site.offset),
                    hash_text(Some(site.hash)),
                ]);
            }
        }
    }
    text.push_str(&table.render());
    let mut table = Table::new(&["STOCK", "FUNCTION / MULTISET", "ONLY STOCK", "ONLY OURS"]);
    for diff in report
        .kcfi
        .function_diffs
        .iter()
        .chain(&report.kcfi.module_multisets)
    {
        table.row([
            object_label(&diff.stock),
            diff.function
                .clone()
                .unwrap_or_else(|| "module-wide multiset".into()),
            hashes_text(&diff.only_stock),
            hashes_text(&diff.only_ours),
        ]);
    }
    text.push_str(&table.render());
    text.push_str("\n2c. Consumer callback targets\n");
    let mut table = Table::new(&[
        "EXPECTED HASH",
        "CONSUMER",
        "TARGET FUNCTIONS",
        "CHECKED BY OURS",
    ]);
    for target in &report.kcfi.cross_module_targets {
        let mut modules: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for function in &target.consumer_targets {
            modules
                .entry(object_label(&function.object))
                .or_default()
                .insert(function.name.clone());
        }
        if modules.is_empty() {
            table.row([
                hash_text(Some(target.hash)),
                "-".into(),
                "-".into(),
                if target.checked_by_ours {
                    "yes"
                } else {
                    "no (no consumer target)"
                }
                .into(),
            ]);
        }
        for (module, functions) in modules {
            table.row([
                hash_text(Some(target.hash)),
                module,
                functions.into_iter().collect::<Vec<_>>().join(", "),
                if target.checked_by_ours {
                    "yes"
                } else {
                    "NO: MISMATCH"
                }
                .into(),
            ]);
        }
    }
    text.push_str(&table.render());
    text.push_str("\nReport 3: layout / offsets (heuristic, informational)\n\n3a. Exported data objects and consumer relocation addends\n");
    let mut table = Table::new(&[
        "STOCK",
        "OBJECT",
        "STOCK SIZE",
        "OUR SIZES",
        "CONSUMER",
        "ADDENDS",
        "OUTSIDE OUR OBJECT",
    ]);
    for check in &report.layout.data_objects {
        let sizes = if check.ours.is_empty() {
            "MISSING".into()
        } else {
            check
                .ours
                .iter()
                .map(|o| format!("{}:{}", object_label(&o.object), o.size))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if check.consumers.is_empty() {
            table.row([
                object_label(&check.stock),
                check.symbol.clone(),
                check.stock_size.to_string(),
                sizes,
                "-".into(),
                "-".into(),
                "-".into(),
            ]);
        } else {
            for consumer in &check.consumers {
                table.row([
                    object_label(&check.stock),
                    check.symbol.clone(),
                    check.stock_size.to_string(),
                    sizes.clone(),
                    object_label(&consumer.consumer),
                    format!("{:?}", consumer.addends),
                    format!("{:?}", consumer.outside_ours),
                ]);
            }
        }
    }
    text.push_str(&table.render());
    text.push_str(&format!(
        "\n3b. Task vendor-data accesses (heuristic, vendor-base {:#x})\n",
        report.layout.vendor_base
    ));
    let mut table = Table::new(&["ROLE", "OBJECT", "FUNCTION / MODULE", "OFFSET/WIDTH:KIND"]);
    for module in &report.layout.vendor_accesses {
        table.row([
            module.role.clone(),
            object_label(&module.object),
            "module set".into(),
            accesses_text(&module.accesses),
        ]);
        for function in &module.functions {
            table.row([
                module.role.clone(),
                object_label(&module.object),
                function.function.name.clone(),
                accesses_text(&function.accesses),
            ]);
        }
    }
    text.push_str(&table.render());
    let mut table = Table::new(&[
        "STOCK",
        "FUNCTION / MODULE",
        "ONLY STOCK (heuristic)",
        "ONLY OURS (heuristic)",
    ]);
    for diff in &report.layout.vendor_diffs {
        table.row([
            object_label(&diff.stock),
            diff.function.clone().unwrap_or_else(|| "module set".into()),
            accesses_text(&diff.only_stock),
            accesses_text(&diff.only_ours),
        ]);
    }
    text.push_str(&table.render());
    for note in &report.notes {
        text.push_str(&format!("\nNote: {note}\n"));
    }
    text
}
