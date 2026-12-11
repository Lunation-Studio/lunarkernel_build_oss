// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;
use serde::Serialize;

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output};
use lunar_core::build::release::{self, ChannelRecord, ReleaseChoice, Target};
use lunar_core::config::Flavor;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::source::version::{self, Channel, Date, ProductVersion, UnameRequest};
use lunar_core::source::{self};

pub(crate) fn cmd_version_next(
    ctx: &Context,
    out: &Output,
    line: Flavor,
    channel: Channel,
    date: Option<Date>,
) -> Result<u8> {
    let released = version::read_releases(&ctx.project.releases_dir(line))?;
    let date = date.unwrap_or_else(Date::today_utc);
    let next = version::next_version(&released, channel, date);
    let document = serde_json::json!({
        "line": line,
        "channel": channel,
        "date": date,
        "version": next.to_string(),
        "latest_released": released.last().map(ToString::to_string),
    });
    out.emit(&document, || format!("{next}\n"))?;
    Ok(EXIT_OK)
}

#[derive(Serialize)]
struct UnameOutput<'a> {
    #[serde(flatten)]
    uname: &'a version::Uname,
    kernel_version_from: Option<&'static str>,
    /// The release channel and its rendered template; `None` with
    /// `--version`.
    channel: Option<ChannelRecord>,
}

pub(crate) fn cmd_version_uname(
    ctx: &Context,
    out: &Output,
    profile_name: &str,
    choice: ReleaseChoice,
    kernel_version: Option<&str>,
    build_sha: Option<&str>,
) -> Result<u8> {
    let mut profile = ctx.project.profile(profile_name)?.clone();
    // The suffixes of unsafe keys come from the plugins that register them,
    // read from the locked vendor; the release reads no other key.
    if profile.writes_unsafe_keys() {
        let index = lunar_core::build::vendor::index(
            &ctx.project,
            &ctx.home,
            &lunar_core::build::vendor::VendorInput::locked(),
        )?;
        lunar_core::plugin::keys::check_profile(&ctx.project, &mut profile, &index)?;
    }
    let profile = &profile;
    let target = Target::resolve(&ctx.project.config.release, choice, profile_name)?;
    let source = ctx.project.source(&profile.source)?;
    let tag = (profile.tag != "latest").then_some(profile.tag.as_str());
    let cached = source::load_tree(&ctx.home, &source.id, tag)?;
    let cached_kernel = cached.as_ref().and_then(|t| t.kernel_version.clone());
    let (kernel_version, kernel_version_from) = match (kernel_version, cached_kernel.as_deref()) {
        (Some(flag), _) => (Some(flag), Some("flag")),
        (None, Some(cached)) => (Some(cached), Some("cache")),
        (None, None) => (None, None),
    };
    // Bad flags are reported before a channel's template reads anything
    // (the release tags of {n}).
    if let Some(kernel_version) = kernel_version {
        version::check_kernel_version(kernel_version)?;
    }
    if let Some(sha) = build_sha {
        version::check_build_sha(sha)?;
    }
    let today = Date::today_utc();
    // The template is rendered as `lunar build --plan` renders it: {x} is
    // the next build of the week and nothing records it. The release gate
    // needs the profile's features and is left to the plan.
    let channel = match &target {
        Target::Channel(channel) => {
            let commit = match build_sha {
                Some(sha) => Some(sha.to_string()),
                None => lunar_core::build::build_commit(&ctx.home, &ctx.project.root),
            };
            let rendered = release::render(&release::RenderInput {
                project_release: &ctx.project.config.release,
                home: &ctx.home,
                fetcher: &ctx.fetcher()?,
                profile,
                source,
                channel,
                date: today,
                commit: commit.as_deref(),
                day_number: choice.day_number(),
            })?;
            Some(ChannelRecord::new(channel, &rendered))
        }
        Target::Version(_) => None,
    };
    let mut uname = version::compute_uname(&UnameRequest {
        profile,
        source,
        name: profile.release_name(&ctx.project.config.release),
        version: match target {
            Target::Version(version) => version,
            Target::Channel(_) => ProductVersion::Nightly(today),
        },
        kernel_version,
        build_sha,
        tree_generation: cached.as_ref().and_then(|t| t.kmi_generation),
        channel: channel.as_ref().map(|c| c.uname.as_str()),
    })
    .map_err(|err| {
        version::hint_missing_sha(err, "pass --build-sha with the commit the version names")
    })?;
    // A channel build's version is its rendered template, as in build.json.
    if let Some(channel) = &channel {
        uname.version.clone_from(&channel.uname);
    }
    let document = UnameOutput {
        uname: &uname,
        kernel_version_from,
        channel,
    };
    out.emit(&document, || {
        let release = match &uname.release {
            Some(release) => format!(
                "{release} ({}/{} characters)",
                uname.length, uname.max_length
            ),
            None => format!(
                "<kernel version>{} (kernel version unknown: pass --kernel-version or run `lunar sources check {}`)",
                uname.suffix, source.id
            ),
        };
        let mut table = FieldBlock::new();
        table.row(["release".to_string(), release]);
        if let Some(channel) = &document.channel {
            table.row([
                "channel".to_string(),
                format!("{} ({})", channel.name, channel.template),
            ]);
        }
        table.row([
            "config".to_string(),
            format!("CONFIG_LOCALVERSION={}", uname.config["CONFIG_LOCALVERSION"]),
        ]);
        table.row(["config".to_string(), "CONFIG_LOCALVERSION_AUTO=n".to_string()]);
        table.row([
            "make".to_string(),
            format!("LOCALVERSION={}", uname.make_vars["LOCALVERSION"]),
        ]);
        table.render()
    })?;
    Ok(EXIT_OK)
}
