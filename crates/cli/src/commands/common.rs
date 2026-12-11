// SPDX-License-Identifier: Apache-2.0
use lunar_core::infra::report::display_lines;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::commands::delegate;
use crate::output::{FieldBlock, Output, fold, fold_key, folded_line};
use crate::{Cli, Command, RunnerArg, Selection};
use lunar_core::ConfigError;
use lunar_core::build::levels::{self, Levels, Refused, Setting};
use lunar_core::build::{self, BaselineOutcome};
use lunar_core::config::lock::Lock;
use lunar_core::config::trust::{self, Trust};
use lunar_core::config::{self as lunar_config, Jobs, LUNAR_VENDOR, Project, Source};
use lunar_core::infra::home::Home;
use lunar_core::infra::remote::HttpFetcher;
use lunar_core::infra::runner::{Runner, SelectContext};
use lunar_core::kmi::KmiReport;
use lunar_core::package;
use lunar_core::source::system_toolchain::Origin;
use lunar_core::tool;

pub(crate) struct Context {
    pub(crate) project: Project,
    pub(crate) home: Home,
    /// `--toolchain`.
    pub(crate) toolchain: Origin,
    /// lunar.lock as the load read and checked it (empty when there is
    /// none). What the checks admitted is what later steps authorize from,
    /// so a lock replaced after the checks changes nothing.
    pub(crate) lock: Lock,
    /// trust.toml as the trust check read and admitted it; empty for a
    /// context loaded without the check. `plugin run --no-sandbox`
    /// authorizes a vendor's plugin from it.
    pub(crate) trust: Trust,
}

impl Context {
    /// Loads the project, checks that `lunar.lock [lunar]` pins this lunar
    /// (`lock.tool_mismatch`; a warning with `--allow-tool-mismatch`) and
    /// that trust.toml lists every source of lunar.toml, the lock and the
    /// project files that is not one of lunar's defaults in its role
    /// (`trust.unconfirmed`). A lunar.lock that exists but does not load is
    /// an error, so that no check is skipped.
    ///
    /// When the lock pins another lunar that `lunar tool install`
    /// installed, the command is handed over to it before anything else of
    /// the project is read ([`delegate::maybe`]).
    pub(crate) fn load(cli: &Cli) -> Result<Self> {
        let mut ctx = Self::load_base(cli, true)?;
        ctx.check_pin(cli)?;
        ctx.check_trust()?;
        Ok(ctx)
    }

    /// [`Context::load`] of a project whose lunar.toml may lack the `lunar`
    /// vendor entry, for `lunar vendor add` (which adds it); every other
    /// problem, the tool pin and the trust check stay.
    pub(crate) fn load_without_lunar_vendor(cli: &Cli) -> Result<Self> {
        let mut ctx = Self::load_with(cli, true, true)?;
        ctx.check_pin(cli)?;
        ctx.check_trust()?;
        Ok(ctx)
    }

    /// [`Context::load`] when the command runs in a project, `None`
    /// outside one; `--project` must name one.
    pub(crate) fn load_optional(cli: &Cli) -> Result<Option<Self>> {
        if cli.project.is_none() && Project::discover(&start_dir(cli)).is_err() {
            return Ok(None);
        }
        Self::load(cli).map(Some)
    }

    /// [`Context::load`] without the trust check, for `lunar trust list`
    /// and `lunar trust init`, which show and write trust.toml.
    pub(crate) fn load_untrusted(cli: &Cli) -> Result<Self> {
        let ctx = Self::load_base(cli, true)?;
        ctx.check_pin(cli)?;
        Ok(ctx)
    }

    /// [`Context::load`] without the tool pin check and without the
    /// hand-over, for `lunar lock --tool`, which writes the pin.
    pub(crate) fn load_unpinned(cli: &Cli) -> Result<Self> {
        let mut ctx = Self::load_base(cli, false)?;
        ctx.check_trust()?;
        Ok(ctx)
    }

    fn check_pin(&self, cli: &Cli) -> Result<()> {
        if let Some(err) = self.lock.tool_mismatch(&tool::running()) {
            if !cli.allow_tool_mismatch {
                return Err(err.into());
            }
            // The pinned version and commit come from lunar.lock.
            lunar_core::infra::progress::warn(&format!(
                "{} (--allow-tool-mismatch)",
                err.problems.join("; ")
            ));
            tool::set_mismatch();
        }
        Ok(())
    }

    /// Checks the project and the lock against trust.toml and keeps what
    /// it read.
    fn check_trust(&mut self) -> Result<()> {
        let trust = Trust::load(&self.project.root)?;
        trust::check(&self.project, &self.lock, &trust)?;
        self.trust = trust;
        Ok(())
    }

    /// The project and its lock (empty when there is none), after the
    /// hand-over when `delegate` is set.
    fn load_base(cli: &Cli, delegate: bool) -> Result<Self> {
        Self::load_with(cli, delegate, false)
    }

    /// [`Context::load_base`], letting a missing `lunar` vendor entry pass
    /// with `lunar_vendor_missing`.
    fn load_with(cli: &Cli, delegate: bool, lunar_vendor_missing: bool) -> Result<Self> {
        let root = Project::discover(&start_dir(cli))?;
        if delegate {
            delegate::maybe(cli, &root)?;
        }
        let project = if lunar_vendor_missing {
            Project::load_without_lunar_vendor(&root)?
        } else {
            Project::load(&root)?
        };
        set_levels(cli, Some(&project.config.lints))?;
        let lock = Lock::load(&project.root)?;
        let home = Home::resolve(
            cli.home.as_deref(),
            &project.root,
            &project.config.general.home,
        );
        let ctx = Self {
            project,
            home,
            toolchain: cli.toolchain.map_or(Origin::Lock, Into::into),
            lock,
            trust: Trust::default(),
        };
        Ok(ctx)
    }

    pub(crate) fn fetcher(&self) -> Result<HttpFetcher> {
        Ok(HttpFetcher::new().with_tmpdir(self.home.tmp_dir()?))
    }

    /// The runner of `--runner` or `general.runner`. A system toolchain is
    /// the host's, so `--toolchain system` picks the host runner for `auto`
    /// and refuses `container`.
    pub(crate) fn runner(&self, choice: Option<RunnerArg>) -> Result<Runner> {
        let mut choice: lunar_config::Runner =
            choice.map_or(self.project.config.general.runner, Into::into);
        if self.toolchain == Origin::System {
            choice = match choice {
                lunar_config::Runner::Container => {
                    return Err(ConfigError::new(
                        "--toolchain system uses the host's compilers, but the runner is container",
                    )
                    .with_code("toolchain.system_needs_host")
                    .with_hint("pass --runner host with --toolchain system (or set general.runner to auto or host)")
                    .into());
                }
                lunar_config::Runner::Auto | lunar_config::Runner::Host => {
                    lunar_config::Runner::Host
                }
            };
        }
        Runner::select(
            choice,
            &SelectContext {
                home: &self.home,
                container: &self.project.config.container,
            },
        )
    }

    pub(crate) fn jobs(&self, requested: Option<Jobs>) -> u32 {
        let cpus =
            std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1));
        requested
            .unwrap_or(self.project.config.general.jobs)
            .resolve(cpus, lunar_config::in_ci())
    }

    pub(crate) fn select(&self, selection: &Selection) -> Result<Vec<&Source>> {
        match (&selection.id, selection.all) {
            (_, true) => Ok(self.project.sources.values().collect()),
            (Some(id), false) => Ok(vec![self.project.source(id)?]),
            (None, false) => Err(ConfigError::new("pass a source id or --all")
                .with_code("cli.argument_invalid")
                .with_hint("select one source id or pass --all")
                .with_next("lunar sources list")
                .into()),
        }
    }
}

/// Sets the levels of the findings of this run (docs/en/spec/errors.md):
/// `--warn` and `--allow` win over LUNAR_WARN and LUNAR_ALLOW, which win over
/// `lints` (`[lints]` of the project's lunar.toml, when a project is loaded);
/// `lunar check --all --strict` and CI keep every lint an error. A target the
/// command line or the environment cannot adjust is `cli.usage`; lunar.toml
/// was checked when the project loaded (`config.invalid`).
pub(crate) fn set_levels(cli: &Cli, lints: Option<&BTreeMap<String, Setting>>) -> Result<()> {
    let flag = matches!(cli.command, Command::Check { strict: true, .. });
    let ci = levels::ci_value(std::env::var_os("CI").as_deref());
    let mut chosen = Levels::new(flag || ci);
    if let Some(lints) = lints {
        chosen = chosen.with_project(lints).map_err(|refused| {
            anyhow::Error::from(
                ConfigError::new(format!("lunar.toml: lints.{refused}"))
                    .with_code("config.invalid")
                    .with_at("lunar.toml")
                    .with_next("lunar explain <code> --kind code"),
            )
        })?;
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let (warn, allow) = (env("LUNAR_WARN"), env("LUNAR_ALLOW"));
    // Each source alone first, to name the one that a refused target is in.
    Levels::default()
        .with_env(warn.as_deref(), None)
        .map_err(|refused| usage("LUNAR_WARN", &refused))?;
    Levels::default()
        .with_env(None, allow.as_deref())
        .map_err(|refused| usage("LUNAR_ALLOW", &refused))?;
    Levels::default()
        .with_cli(&cli.warn, &[])
        .map_err(|refused| usage("--warn", &refused))?;
    Levels::default()
        .with_cli(&[], &cli.allow)
        .map_err(|refused| usage("--allow", &refused))?;
    chosen = chosen
        .with_env(warn.as_deref(), allow.as_deref())
        .and_then(|levels| levels.with_cli(&cli.warn, &cli.allow))
        .map_err(|refused| usage("--warn/--allow", &refused))?;
    static NOTED: AtomicBool = AtomicBool::new(false);
    if chosen.ignores_lowered_lints() && !NOTED.swap(true, Ordering::Relaxed) {
        lunar_core::infra::progress::note(&format!(
            "{} keeps every lint an error; what lowers or hides lints in --warn, --allow, LUNAR_WARN, LUNAR_ALLOW and lunar.toml [lints] does not apply",
            if flag { "--strict" } else { "CI" }
        ));
    }
    levels::set(chosen);
    Ok(())
}

fn usage(place: &str, refused: &Refused) -> anyhow::Error {
    ConfigError::new(format!("{place} {refused}"))
        .with_code("cli.usage")
        .with_hint("--warn takes lints or the code of a lint; --allow also notes, or the code of a note; the class of every code is in docs/en/spec/errors.md")
        .with_next(format!("lunar explain {} --kind code", refused.target))
        .into()
}

pub(crate) fn start_dir(cli: &Cli) -> PathBuf {
    cli.project.clone().unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_000_000.0)
}

pub(crate) fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

pub(crate) fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "-".to_string(), |r| format!("{:.1}%", r * 100.0))
}

pub(crate) fn kmi_text(report: &KmiReport) -> String {
    const SHOWN: usize = 10;
    let mut table = FieldBlock::new();
    table.row([
        "kmi".to_string(),
        if report.passed { "passed" } else { "FAILED" }.to_string(),
    ]);
    table.row(["symvers".to_string(), report.symvers.clone()]);
    if let Some(official) = &report.official {
        table.row([
            "official".to_string(),
            format!(
                "{} STG symbols, {} exported by this build, {} CRCs match, {} mismatch, {} set by features, {} not exported (informational)",
                official.stg_symbols,
                official.compared,
                official.matched,
                official.mismatches.len(),
                official.overridden.len(),
                official.missing.len()
            ),
        ]);
    }
    if let Some(baseline) = &report.baseline {
        table.row([
            "baseline".to_string(),
            format!(
                "{} exports; CRC changed {}, removed {}, module changed {}, type changed {}; added {} (informational)",
                baseline.baseline_exports,
                baseline.crc_changed.len(),
                baseline.removed.len(),
                baseline.module_changed.len(),
                baseline.type_changed.len(),
                baseline.added.len()
            ),
        ]);
    }
    for list in &report.symbol_lists {
        table.row([
            "symbol list".to_string(),
            format!(
                "{}: {} listed, {} not exported by this build (informational)",
                list.file,
                list.listed,
                list.missing.len()
            ),
        ]);
    }
    for module in &report.modules {
        table.row([
            "module".to_string(),
            format!(
                "{}: {}, {}, {} undefined / {} versioned symbols, {}, vermagic {} (informational)",
                module.file,
                if module.passed() { "ok" } else { "FAILED" },
                module.compatibility.as_str(),
                module.undefined,
                module.versioned,
                if module.signed { "signed" } else { "unsigned" },
                match module.vermagic_matches_release {
                    Some(true) => "matches the kernel release",
                    Some(false) => "differs from the kernel release",
                    None => "not compared",
                }
            ),
        ]);
    }
    let mut text = table.render();
    for failure in &report.failures {
        text.push_str(&format!("failure: {}\n", display_lines(failure)));
    }
    for module in &report.modules {
        for symbol in module.unresolved.iter().take(SHOWN) {
            text.push_str(&format!(
                "  {} needs unresolved symbol {symbol}\n",
                module.file
            ));
        }
        for change in module.crc_mismatches.iter().take(SHOWN) {
            text.push_str(&format!(
                "  {} CRC mismatch {}: kernel {}, module {}\n",
                module.file, change.symbol, change.old, change.new
            ));
        }
        for symbol in module.lunar_only.iter().take(SHOWN) {
            text.push_str(&format!(
                "  {} needs {symbol}, which only this build provides\n",
                module.file
            ));
        }
    }
    if let Some(official) = &report.official {
        for change in official.mismatches.iter().take(SHOWN) {
            text.push_str(&format!(
                "  CRC mismatch {}: official {}, built {}\n",
                change.symbol, change.old, change.new
            ));
        }
        for o in &official.overridden {
            text.push_str(&format!(
                "  CRC of {} set by feature {}: official {}, built {}\n",
                o.symbol, o.feature, o.official, o.built
            ));
        }
    }
    if let Some(baseline) = &report.baseline {
        for change in baseline
            .crc_changed
            .iter()
            .chain(&baseline.module_changed)
            .chain(&baseline.type_changed)
            .take(SHOWN)
        {
            text.push_str(&format!(
                "  changed {}: {} -> {}\n",
                change.symbol, change.old, change.new
            ));
        }
        for symbol in baseline.removed.iter().take(SHOWN) {
            text.push_str(&format!("  removed {symbol}\n"));
        }
    }
    for warning in &report.warnings {
        text.push_str(&format!("warning: {}\n", display_lines(warning)));
    }
    for note in &report.notes {
        text.push_str(&format!("note: {}\n", display_lines(note)));
    }
    for line in levels::summary_lines(std::iter::empty(), &report.suppressed) {
        text.push_str(&format!("{line}\n"));
    }
    text
}

/// Formatted findings (`<code> <level> ...`) with the level styled, then
/// the counts of the lowered and the hidden ones
/// ([`levels::summary_of_lines`]). Findings that one cause reports at many
/// places print once with a count, unless `-v`.
pub(crate) fn finding_lines(
    out: &Output,
    lines: &[String],
    suppressed: &BTreeMap<String, usize>,
) -> String {
    let keys: Vec<String> = lines.iter().map(|line| line_key(line)).collect();
    let mut text = String::new();
    for (index, more) in fold(&keys, out.is_verbose()) {
        text.push_str(&out.paint().finding(&lines[index]));
        text.push('\n');
        if more > 0 {
            text.push_str(&folded_line(more));
        }
    }
    for line in levels::summary_of_lines(lines, suppressed) {
        text.push_str(&format!("{line}\n"));
    }
    text
}

/// The `findings` section that ends `build --plan` and `profile show
/// --resolved`: [`finding_lines`] indented under the heading, empty when
/// there are none.
pub(crate) fn findings_section(
    out: &Output,
    lines: &[String],
    suppressed: &BTreeMap<String, usize>,
) -> String {
    let body = finding_lines(out, lines, suppressed);
    if body.is_empty() {
        return String::new();
    }
    let mut text = "\nfindings\n".to_string();
    for line in body.lines() {
        text.push_str("  ");
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// `<device> (branch <branch>)`, how the text output names a device.
pub(crate) fn device_label(device: &lunar_core::build::show::ShownDevice) -> String {
    format!("{} (branch {})", device.device, device.branch)
}

/// The REPOSITORY cell of a feature: the `lunar.toml` entry of its
/// repository, `lunar` for lunar's own.
pub(crate) fn repository_label(repository: Option<&str>) -> String {
    repository.unwrap_or("lunar").to_string()
}

/// The [`fold_key`] of a formatted finding: its code, its level and its
/// message without its place (the first word after the level). A line
/// without a level after its first word is not a finding: only the same
/// line folds with it.
fn line_key(line: &str) -> String {
    let mut words = line.splitn(4, ' ');
    let (code, level) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    if !matches!(level, "error" | "warning" | "note") {
        return format!("\n{line}");
    }
    let _place = words.next();
    fold_key(code, level, words.next().unwrap_or(""))
}

pub(crate) fn record_table(record: &build::BuildRecord, location: &str) -> FieldBlock {
    let mut table = FieldBlock::new();
    table.row(["build id".to_string(), record.build_id.clone()]);
    table.row([
        "source".to_string(),
        format!(
            "{} {} ({})",
            record.source,
            record.tag,
            short(&record.commit)
        ),
    ]);
    if let Some(profile) = &record.profile {
        table.row(["profile".to_string(), profile.clone()]);
    }
    if let Some(version) = &record.version {
        table.row(["version".to_string(), version.clone()]);
    }
    table.row(["kernel release".to_string(), record.kernel_release.clone()]);
    table.row([
        "runner".to_string(),
        match &record.image_reference {
            Some(image) => format!("{} ({image})", record.runner),
            None => record.runner.clone(),
        },
    ]);
    table.row([
        "jobs".to_string(),
        format!(
            "{} requested, {} used{}",
            record.jobs_requested,
            record.jobs_used,
            if record.retries.is_empty() {
                String::new()
            } else {
                " (retried after the build was killed)".to_string()
            }
        ),
    ]);
    table.row([
        "image".to_string(),
        format!(
            "sha256 {} ({} MB)",
            record.image_sha256,
            mb(record.image_bytes)
        ),
    ]);
    table.row([
        "symvers".to_string(),
        format!(
            "{}{}",
            record.symvers,
            if record.symvers_fallback {
                " (fallback: make Image did not write vmlinux.symvers, modules were built)"
            } else {
                ""
            }
        ),
    ]);
    table.row([
        "phases".to_string(),
        record
            .phases
            .iter()
            .map(|p| format!("{} {:.0}s", p.name, p.seconds))
            .collect::<Vec<_>>()
            .join(", ")
            + &format!(", total {:.0}s", record.total_seconds),
    ]);
    table.row([
        "peak rss".to_string(),
        match (record.peak_rss_kb, record.cgroup_peak_bytes) {
            (Some(kb), Some(bytes)) => format!(
                "largest process {:.0} MB, container cgroup {:.0} MB",
                kb as f64 / 1024.0,
                bytes as f64 / 1_048_576.0
            ),
            (Some(kb), None) => format!("largest process {:.0} MB", kb as f64 / 1024.0),
            _ => "-".to_string(),
        },
    ]);
    if let Some(ccache) = &record.ccache {
        table.row([
            "ccache".to_string(),
            format!(
                "{} hits, {} misses, hit rate {} ({})",
                ccache.hits,
                ccache.misses,
                percent(ccache.hit_rate),
                ccache.dir
            ),
        ]);
    }
    if !record.deleted_files.is_empty() {
        table.row(["deleted".to_string(), record.deleted_files.join(", ")]);
    }
    if !record.extra_files.is_empty() {
        table.row(["also saved".to_string(), record.extra_files.join(", ")]);
    }
    // One row for each repository with features, lunar's as `vendor`.
    for row in &record.vendors {
        let vendor = &row.record;
        table.row([
            if row.id == LUNAR_VENDOR {
                "vendor".to_string()
            } else {
                format!("vendor {}", row.id)
            },
            match (&vendor.commit, &vendor.path) {
                (Some(commit), _) => format!("locked commit {}", short(commit)),
                (None, Some(path)) => format!("working tree {path} (dirty)"),
                (None, None) => "-".to_string(),
            },
        ]);
    }
    if !record.features.is_empty() {
        table.row([
            "features".to_string(),
            record
                .features
                .iter()
                .map(|f| format!("{} ({})", f.name, f.mode))
                .collect::<Vec<_>>()
                .join(", "),
        ]);
    }
    if !record.patches.is_empty() {
        table.row([
            "patches".to_string(),
            format!("{} applied", record.patches.len()),
        ]);
    }
    if !record.modules.is_empty() {
        table.row([
            "modules".to_string(),
            record
                .modules
                .iter()
                .map(|m| format!("{} ({} bytes, sha256 {})", m.path, m.size, short(&m.sha256)))
                .collect::<Vec<_>>()
                .join(", "),
        ]);
    }
    if !record.expect.modules_not_loaded.is_empty() {
        table.row([
            "modules not loaded".to_string(),
            record.expect.modules_not_loaded.describe().join(", "),
        ]);
    }
    if !record.unsafe_options.is_empty() {
        table.row(["UNSAFE".to_string(), record.unsafe_options.join(", ")]);
    }
    if !record.assertions.is_empty() {
        table.row([
            "assertions".to_string(),
            format!("{} configuration options verified", record.assertions.len()),
        ]);
    }
    table.row([
        "signing key".to_string(),
        format!(
            "sha256 {}{}{}",
            record.signing_key.sha256,
            if record.signing_key.generated {
                " (generated by this build)"
            } else {
                ""
            },
            if record.signing_key.restored && record.signing_key.unchanged_after_build {
                " (reused)"
            } else {
                ""
            }
        ),
    ]);
    if let Some(package) = &record.package {
        package_rows(&mut table, package);
    }
    table.row(["location".to_string(), location.to_string()]);
    table
}

pub(crate) fn package_rows(table: &mut FieldBlock, record: &package::PackageRecord) {
    table.row(["package".to_string(), record.name.clone()]);
    table.row(["package path".to_string(), record.path.clone()]);
    table.row([
        "package sha256".to_string(),
        format!("{} ({} MB)", record.sha256, mb(record.size)),
    ]);
    table.row(["ak3 commit".to_string(), record.ak3_commit.clone()]);
}

pub(crate) fn baseline_document(outcome: &BaselineOutcome, exit_code: u8) -> serde_json::Value {
    serde_json::json!({
        "baseline": outcome.dir.display().to_string(),
        "skipped": outcome.skipped,
        "build": outcome.record,
        "kmi": outcome.kmi,
        "exit_code": exit_code,
    })
}

pub(crate) fn baseline_text(outcome: &BaselineOutcome) -> String {
    let mut text = match &outcome.record {
        Some(record) => record_table(record, &outcome.dir.display().to_string()).render(),
        None => format!(
            "baseline already exists: {} (use --force to build it again)\n",
            outcome.dir.display()
        ),
    };
    if let Some(report) = &outcome.kmi {
        text.push('\n');
        text.push_str(&kmi_text(report));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::line_key;

    #[test]
    fn findings_fold_by_code_level_and_message_and_other_lines_only_when_equal() {
        assert_eq!(
            line_key("W-X warning a.toml: 3 things"),
            line_key("W-X warning b.toml:7: 12 things")
        );
        assert_ne!(
            line_key("W-X warning a.toml: 3 things"),
            line_key("W-Y warning a.toml: 3 things")
        );
        assert_ne!(
            line_key("unsafe option a is enabled in this build"),
            line_key("unsafe option b is enabled in this build")
        );
        assert_eq!(
            line_key("unsafe option a is enabled in this build"),
            line_key("unsafe option a is enabled in this build")
        );
    }
}
