// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use crate::commands::common::{Context, mb};
use crate::output::{FieldBlock, Output, dash};
use lunar_core::infra::container::{self, Podman};
use lunar_core::infra::error::{ErrorDetails, ErrorExt};
use lunar_core::infra::report::{EXIT_FAILURE, EXIT_OK};

pub(crate) fn cmd_container_build(ctx: &Context, out: &Output) -> Result<u8> {
    let config = &ctx.project.config.container;
    if container::resolve_engine(config.engine)?.is_none() {
        return Err(
            anyhow::anyhow!("no container engine is available (install podman)").coded(
                ErrorDetails::new("container.engine_missing")
                    .hint("install podman and make it available in PATH")
                    .next("lunar container status"),
            ),
        );
    }
    ctx.home.ensure()?;
    let podman = Podman::new(&ctx.home, config.storage_driver)?;
    let spec = container::load_image(&ctx.home, &config.image)?;
    let built = lunar_core::infra::progress::step(
        lunar_core::infra::progress::Verb::Compiling,
        &format!("container image {}", spec.reference),
        |_| container::build_image(&ctx.home, &podman, &spec, !out.is_json()),
    )?;
    out.emit(&built, || {
        let mut table = FieldBlock::new();
        table.row(["image".to_string(), built.reference.clone()]);
        table.row(["driver".to_string(), built.driver.clone()]);
        table.row([
            "image size".to_string(),
            format!("{} MB", mb(built.image_bytes)),
        ]);
        table.row([
            "podman dir".to_string(),
            format!("{} ({} MB)", built.storage, mb(built.storage_bytes)),
        ]);
        table.row(["seconds".to_string(), format!("{:.1}", built.seconds)]);
        table.row(["log".to_string(), built.log.clone()]);
        table.render()
    })?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_container_status(ctx: &Context, out: &Output) -> Result<u8> {
    let config = &ctx.project.config.container;
    let podman = Podman::new(&ctx.home, config.storage_driver)?;
    let spec = container::load_image(&ctx.home, &config.image)?;
    let status = container::status(&podman, &spec, config.engine)?;
    out.emit(&status, || {
        let mut table = FieldBlock::new();
        table.row(["engine".to_string(), status.engine.clone()]);
        table.row(["version".to_string(), dash(status.version.as_deref())]);
        table.row([
            "storage driver".to_string(),
            format!(
                "{} (configured {})",
                dash(status.active_driver.as_deref()),
                status.configured_driver
            ),
        ]);
        table.row(["storage".to_string(), status.storage.clone()]);
        table.row(["image".to_string(), status.image.clone()]);
        table.row([
            "image built".to_string(),
            if status.image_present { "yes" } else { "no" }.to_string(),
        ]);
        table.row([
            "image size".to_string(),
            status
                .image_bytes
                .map_or_else(|| "-".to_string(), |b| format!("{} MB", mb(b))),
        ]);
        table.row([
            "storage size".to_string(),
            format!("{} MB", mb(status.storage_bytes)),
        ]);
        if let Some(error) = &status.error {
            table.row(["error".to_string(), error.clone()]);
        }
        table.render()
    })?;
    Ok(if status.ready { EXIT_OK } else { EXIT_FAILURE })
}
