// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use serde::Serialize;

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output, dash};
use lunar_core::device::verify::{self};
use lunar_core::infra::report::{EXIT_OK, display_lines};
use lunar_core::kmi::kernelinfo::{self, Comparison, KernelInfo};

#[derive(Serialize)]
struct KernelInspectOutput<'a> {
    path: String,
    header_version: Option<u32>,
    compression: &'a str,
    #[serde(flatten)]
    info: &'a KernelInfo,
    comparison: Option<&'a Comparison>,
}

pub(crate) fn cmd_kernel_inspect(
    ctx: Option<&Context>,
    out: &Output,
    image: &std::path::Path,
    compare: Option<&str>,
) -> Result<u8> {
    let loaded = kernelinfo::load_kernel(image)?;
    let info = kernelinfo::inspect(&loaded.image);
    let comparison = match (ctx, compare) {
        (Some(ctx), Some(selector)) => {
            let direct = std::path::Path::new(selector);
            let dist = if direct.join("Image").is_file() {
                direct.to_path_buf()
            } else {
                verify::resolve_build(&ctx.home, selector)?.1
            };
            Some(kernelinfo::compare(
                &info,
                &kernelinfo::load_our_kernel(&dist)?,
            ))
        }
        _ => None,
    };
    let document = KernelInspectOutput {
        path: image.display().to_string(),
        header_version: loaded.header_version,
        compression: loaded.compression.as_str(),
        info: &info,
        comparison: comparison.as_ref(),
    };
    out.emit(&document, || {
        kernel_inspect_text(image, &loaded, &info, comparison.as_ref())
    })?;
    Ok(EXIT_OK)
}

fn kernel_inspect_text(
    path: &std::path::Path,
    loaded: &kernelinfo::LoadedKernel,
    info: &KernelInfo,
    comparison: Option<&Comparison>,
) -> String {
    let mut table = FieldBlock::new();
    table.row(["file".to_string(), path.display().to_string()]);
    table.row([
        "image".to_string(),
        format!(
            "{} bytes{}, {}{}",
            info.image_size,
            if info.arm64_image {
                ", arm64 Image"
            } else {
                ""
            },
            loaded.compression.as_str(),
            loaded
                .header_version
                .map(|v| format!(", boot image header v{v}"))
                .unwrap_or_default()
        ),
    ]);
    table.row(["banner".to_string(), dash(info.banner.as_deref())]);
    table.row([
        "kmi".to_string(),
        info.kmi
            .as_ref()
            .map_or_else(|| "-".to_string(), |kmi| kmi.label()),
    ]);
    table.row([
        "config".to_string(),
        info.config.as_ref().map_or("none".to_string(), |config| {
            format!(
                "{} options, {} set",
                config.len(),
                config.values().flatten().count()
            )
        }),
    ]);
    table.row([
        "kallsyms".to_string(),
        info.kallsyms.as_ref().map_or("none".to_string(), |k| {
            format!(
                "{} symbols, _text {:#x}, offsets {}{}",
                k.symbols.len(),
                k.text,
                match k.offsets {
                    kernelinfo::OffsetsPlacement::BeforeNames => "before the names",
                    kernelinfo::OffsetsPlacement::AfterTokens => "after the tokens",
                },
                if k.seqs_of_names {
                    ", seqs_of_names"
                } else {
                    ""
                }
            )
        }),
    ]);
    let gpl = info.exports.iter().filter(|e| e.gpl).count();
    table.row([
        "exports".to_string(),
        format!(
            "{} ({} GPL-only, {} namespaced)",
            info.exports.len(),
            gpl,
            info.exports
                .iter()
                .filter(|e| !e.namespace.is_empty())
                .count()
        ),
    ]);
    for (name, hashes) in info
        .rust_crates
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "kernel" | "core" | "alloc" | "pin_init"))
    {
        table.row([format!("rust {name}"), hashes.join(", ")]);
    }
    let mut text = table.render();
    for warning in &info.warnings {
        text.push_str(&format!("warning: {}\n", display_lines(warning)));
    }
    if let Some(comparison) = comparison {
        text.push_str(&comparison_text(comparison));
    }
    text
}

fn list_sample<T>(text: &mut String, title: &str, items: &[T], show: impl Fn(&T) -> String) {
    const SAMPLE: usize = 15;
    text.push_str(&format!("\n{title}: {}\n", items.len()));
    for item in items.iter().take(SAMPLE) {
        text.push_str(&format!("  {}\n", show(item)));
    }
    if items.len() > SAMPLE {
        text.push_str(&format!(
            "  ... {} more (use --json for the full list)\n",
            items.len() - SAMPLE
        ));
    }
}

fn comparison_text(comparison: &Comparison) -> String {
    let mut text = format!(
        "\ncompared with  {}\nstock           {}\n",
        dash(comparison.our_release.as_deref()),
        dash(comparison.stock_release.as_deref())
    );
    let value = |v: &Option<String>| v.clone().unwrap_or_else(|| "is not set".to_string());
    let (vendor, disabled): (Vec<_>, Vec<_>) = comparison
        .config_only_stock
        .iter()
        .partition(|d| d.absent_in_ours);
    list_sample(
        &mut text,
        "options set in the image and unknown to our .config (likely vendor additions)",
        &vendor,
        |d| format!("{}={}", d.name, value(&d.stock)),
    );
    list_sample(
        &mut text,
        "options set in the image and not set in ours",
        &disabled,
        |d| format!("{}={}", d.name, value(&d.stock)),
    );
    list_sample(
        &mut text,
        "options with a different value",
        &comparison.config_differs,
        |d| {
            format!(
                "{}: stock {} ours {}",
                d.name,
                value(&d.stock),
                value(&d.ours)
            )
        },
    );
    list_sample(
        &mut text,
        "options set only in ours",
        &comparison.config_only_ours,
        |d| format!("{}={}", d.name, value(&d.ours)),
    );
    list_sample(
        &mut text,
        "exported by the image only",
        &comparison.extra_exports,
        |e| format!("{} {}{}", e.name, e.crc, if e.gpl { " (GPL)" } else { "" }),
    );
    list_sample(
        &mut text,
        "exported by ours only",
        &comparison.missing_exports,
        Clone::clone,
    );
    list_sample(
        &mut text,
        "exported by both with a different CRC",
        &comparison.crc_differs,
        |c| format!("{} stock {} ours {}", c.name, c.stock, c.ours),
    );
    list_sample(
        &mut text,
        "functions in the image's kallsyms and not in our System.map",
        &comparison.extra_functions,
        Clone::clone,
    );
    text.push_str(&format!(
        "\nfunctions in our System.map and not in the image: {}\n",
        comparison.missing_function_count
    ));
    text
}
