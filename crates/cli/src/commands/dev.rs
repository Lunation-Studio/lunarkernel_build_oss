use std::fmt::Write as _;

use anyhow::Result;
use clap::Subcommand;

use lunar_core::dev::{CommitState, Dev, ExportReport, StatusReport};
use lunar_core::infra::report::{EXIT_OK, display_text};

use crate::commands::common::Context;
use crate::output::{FieldBlock, Output};
use crate::{Cli, VendorDir, selected_args};

#[derive(Subcommand)]
pub(crate) enum DevCommand {
    /// Create an independent Git tree and commit the profile's patch queue
    Start {
        /// Profile name
        profile: String,
        /// Planned feature IDs or aliases to edit individually (default: all owners)
        features: Vec<String>,
        /// Vendor working tree to read and export to (default: the local clone of the --vendor
        /// repository; `ID=` selects that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// The repository with features that the session edits and exports to: an entry of
        /// lunar.toml without ref (default lunar); the others are read at their locked commits
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
    },
    /// Commit a new patch of a selected feature
    New {
        /// Selected feature ID
        feature: String,
        /// Commit message (open Git's editor when omitted)
        #[arg(short, value_name = "MESSAGE")]
        message: Option<String>,
        /// Stage modified and deleted tracked files before committing
        #[arg(short)]
        all: bool,
        /// Choose the profile explicitly (default: the current or only dev tree)
        #[arg(long)]
        profile: Option<String>,
    },
    /// Show patch changes and report problems in the dev tree
    Status {
        /// Profile name (default: the current or only dev tree)
        profile: Option<String>,
    },
    /// Verify the patch queue and export commits to patch files
    Export {
        /// Profile name (default: the current or only dev tree)
        profile: Option<String>,
        /// Number selected feature patches in commit order, including existing patches
        #[arg(long)]
        renumber: bool,
        /// Show what would change without writing patch files or refs
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a dev tree after checking for work that would be lost
    Remove {
        /// Profile name (default: the current or only dev tree)
        profile: Option<String>,
        /// Discard unexported work and delete the dev tree
        #[arg(long)]
        force: bool,
    },
}

pub(crate) fn run(cli: &Cli, out: &Output, command: &DevCommand) -> Result<u8> {
    let ctx = Context::load(cli)?;
    let dev = Dev::new(&ctx.project, &ctx.home);
    let cwd = std::env::current_dir()?;
    match command {
        DevCommand::Start {
            profile,
            features,
            vendor_dir,
            vendor,
        } => {
            let (id, dir) = selected_args(vendor.as_deref(), vendor_dir)?;
            let report = dev.start_of(profile, features, &id, dir.as_deref(), &ctx.fetcher()?)?;
            out.emit(&report, || {
                let mut table = FieldBlock::new();
                table.row(["profile".to_string(), report.profile.clone()]);
                table.row(["source".to_string(), report.source.clone()]);
                table.row(["tag".to_string(), report.tag.clone()]);
                table.row(["base".to_string(), report.base.clone()]);
                table.row([
                    "tree".to_string(),
                    display_text(&report.tree.display().to_string()),
                ]);
                table.row([
                    "vendor".to_string(),
                    display_text(&report.vendor_dir.display().to_string()),
                ]);
                if let Some(vendor) = &report.vendor {
                    table.row(["repository".to_string(), vendor.clone()]);
                }
                table.row([
                    "selected".to_string(),
                    report
                        .selected
                        .as_ref()
                        .map_or_else(|| "all".to_string(), |ids| ids.join(", ")),
                ]);
                table.row(["patches".to_string(), report.patches.to_string()]);
                table.row(["commits".to_string(), report.commits.to_string()]);
                format!(
                    "{}Edit in the tree, commit (`lunar dev new <feature>` for a new patch), \
                     then run `lunar dev export`.\n",
                    table.render()
                )
            })?;
        }
        DevCommand::New {
            feature,
            message,
            all,
            profile,
        } => {
            let report =
                dev.new_commit(profile.as_deref(), &cwd, feature, message.as_deref(), *all)?;
            out.emit(&report, || {
                format!("{}  {}\n", report.commit, report.feature)
            })?;
        }
        DevCommand::Status { profile } => {
            let report = dev.status(profile.as_deref(), &cwd)?;
            out.emit(&report, || status_text(&report))?;
        }
        DevCommand::Export {
            profile,
            renumber,
            dry_run,
        } => {
            let report = dev.export(profile.as_deref(), &cwd, *renumber, *dry_run)?;
            out.emit(&report, || export_text(&report))?;
        }
        DevCommand::Remove { profile, force } => {
            let report = dev.remove(profile.as_deref(), &cwd, *force)?;
            out.emit(&report, || {
                format!(
                    "removed {}\n",
                    display_text(&report.removed.display().to_string())
                )
            })?;
        }
    }
    Ok(EXIT_OK)
}

fn status_text(report: &StatusReport) -> String {
    let mut text = String::new();
    let mut unchanged = 0;
    for commit in &report.commits {
        match commit.state {
            CommitState::Unchanged => unchanged += 1,
            CommitState::Modified => writeln!(
                text,
                "modified  {}",
                display_text(commit.path.as_deref().unwrap_or_default())
            )
            .unwrap(),
            CommitState::New => writeln!(
                text,
                "new       {}  {}",
                commit.owner,
                display_text(&commit.subject)
            )
            .unwrap(),
            CommitState::Base => writeln!(
                text,
                "base      {}  {}",
                commit.commit,
                display_text(&commit.subject)
            )
            .unwrap(),
        }
    }
    for change in &report.removed {
        writeln!(text, "removed   {}", display_text(&change.path)).unwrap();
    }
    for path in &report.untracked {
        writeln!(text, "untracked {}", display_text(path)).unwrap();
    }
    writeln!(text, "{unchanged} unchanged").unwrap();
    for problem in &report.problems {
        writeln!(text, "{}: {}", problem.code, display_text(&problem.text())).unwrap();
    }
    text
}

fn export_text(report: &ExportReport) -> String {
    let mut text = String::new();
    if report.dry_run {
        text.push_str("dry run\n");
    }
    for (label, paths) in [
        ("written", &report.written),
        ("added", &report.added),
        ("removed", &report.removed),
    ] {
        for path in paths {
            writeln!(text, "{label:8}  {}", display_text(path)).unwrap();
        }
    }
    for entry in &report.renamed {
        writeln!(
            text,
            "renamed   {} -> {}",
            display_text(&entry.from),
            display_text(&entry.to)
        )
        .unwrap();
    }
    writeln!(
        text,
        "{} unchanged, {} commits rewritten",
        report.unchanged, report.commits_rewritten
    )
    .unwrap();
    for entry in &report.other_branches {
        writeln!(
            text,
            "note: {} also has patches for {}; this export did not change them",
            entry.owner,
            entry.branches.join(", ")
        )
        .unwrap();
    }
    text
}
