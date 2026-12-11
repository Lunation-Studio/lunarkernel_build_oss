// SPDX-License-Identifier: Apache-2.0
use std::io::{BufRead, Write};

use anyhow::Result;
use serde::Serialize;

use crate::Cli;
use crate::commands::common::{Context, start_dir};
use crate::output::{Output, Table};
use lunar_core::ConfigError;
use lunar_core::build::vendor;
use lunar_core::config::Project;
use lunar_core::config::lock::Lock;
use lunar_core::config::trust::{
    self, Added, Confirmer, PluginLevel, TRUST_FILE, Trust, display_url,
};
use lunar_core::infra::home::Home;
use lunar_core::infra::report::EXIT_OK;
use lunar_core::plugin::Permission;

/// Whether lunar asks on the terminal before it writes sources: only when
/// both stdin and stderr are terminals and the output is not `--json`.
/// Otherwise trust.toml decides, and an explicit `lunar trust` command is
/// the confirmation.
pub(crate) fn interactive(json: bool, stdin_tty: bool, stderr_tty: bool) -> bool {
    !json && stdin_tty && stderr_tty
}

/// Asks on the terminal before sources are written.
pub(crate) struct TerminalConfirmer;

impl Confirmer for TerminalConfirmer {
    fn ask(&self, shown: &str, question: &str) -> bool {
        // The live region of the progress would draw over the question.
        lunar_core::infra::progress::pause();
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "{shown}{question}");
        let _ = err.flush();
        let mut answer = String::new();
        if std::io::stdin().lock().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

#[derive(Serialize)]
struct Source<'a> {
    kind: &'a str,
    id: &'a str,
    url: &'a str,
    /// The form trust.toml stores; `None` when the URL is not accepted.
    normalized: Option<&'a str>,
    from: &'a str,
    at: &'a str,
    trusted: bool,
    /// The level of the trust.toml entry; `None` when untrusted.
    plugins: Option<PluginLevel>,
    /// Whether the trust.toml entry has `features = true`.
    #[serde(skip)]
    features: bool,
    /// The permission of a locked plugin, or `host` for a build repository
    /// of lunar other than its own; `None` for other sources.
    permission: Option<Permission>,
}

#[derive(Serialize)]
struct Entry<'a> {
    url: &'a str,
    plugins: PluginLevel,
    /// Whether the repository may put code into the kernel build
    /// (`features = true`).
    features: bool,
    /// Whether a required source has this URL.
    used: bool,
}

/// `lunar trust list`: every source that needs trust, and whether it has.
pub(crate) fn cmd_trust_list(ctx: &Context, out: &Output) -> Result<u8> {
    let root = &ctx.project.root;
    let trust = Trust::load(root)?;
    let required = trust::required(&ctx.project, &Lock::load(root)?);
    let sources: Vec<Source> = required
        .iter()
        .map(|r| {
            let entry = r.normalized.as_deref().and_then(|n| trust.entry(n));
            Source {
                kind: r.kind,
                id: &r.id,
                url: &r.url,
                normalized: r.normalized.as_deref(),
                from: &r.from,
                at: &r.at,
                trusted: entry.is_some(),
                plugins: entry.map(|e| e.plugins),
                features: entry.is_some_and(|e| e.features),
                permission: r.permission,
            }
        })
        .collect();
    let entries: Vec<Entry> = trust
        .trusted
        .iter()
        .map(|e| Entry {
            url: &e.url,
            plugins: e.plugins,
            features: e.features,
            used: required
                .iter()
                .any(|r| r.normalized.as_deref() == Some(e.url.as_str())),
        })
        .collect();
    let document = serde_json::json!({
        "schema_version": 1,
        "file": TRUST_FILE,
        "exists": Trust::exists(root),
        "sources": sources,
        "trusted": entries,
    });
    out.emit(&document, || {
        let mut table = Table::new(&[
            "KIND",
            "ID",
            "URL",
            "FROM",
            "AT",
            "TRUSTED",
            "PLUGINS",
            "PERMISSION",
        ]);
        for s in &sources {
            table.row([
                s.kind.to_string(),
                s.id.to_string(),
                s.normalized.map_or_else(
                    || format!("\"{}\" (not accepted)", display_url(s.url)),
                    str::to_string,
                ),
                s.from.to_string(),
                s.at.to_string(),
                if s.trusted { "yes" } else { "no" }.to_string(),
                // The level, then `features` when the entry lets the
                // repository put code into the kernel build.
                match (s.plugins, s.features) {
                    (Some(level), true) => format!("{}, features", level.shown()),
                    (Some(level), false) => level.shown().to_string(),
                    (None, _) => "-".to_string(),
                },
                s.permission.map_or("-", Permission::shown).to_string(),
            ]);
        }
        let mut text = table.render();
        for e in entries.iter().filter(|e| !e.used) {
            text.push_str(&format!(
                "{TRUST_FILE} also trusts {}{} (no source uses it)\n",
                e.url,
                if e.features { ", with features" } else { "" }
            ));
        }
        if sources.is_empty() {
            text.push_str("no source needs trust: the project uses lunar's defaults only\n");
        }
        text
    })?;
    Ok(EXIT_OK)
}

/// `lunar trust add <url> [--plugins <level>] [--features]`: trusts one
/// source, or changes the plugin level of a trusted one; `--features`
/// lets it put code into the kernel build, once each commit that
/// lunar.lock locks from it for a repository with features is on the main
/// branch of its URL. Running it is the confirmation.
pub(crate) fn cmd_trust_add(
    cli: &Cli,
    out: &Output,
    url: &str,
    plugins: Option<PluginLevel>,
    features: bool,
) -> Result<u8> {
    let root = Project::discover(&start_dir(cli))?;
    // A full URL, or the stored form host[:port]/path.
    let parsed = if url.contains("://") || url.contains('@') {
        trust::normalize(url)
    } else {
        trust::parse_normalized(url)
    };
    let normalized = match parsed {
        Ok(normalized) => normalized,
        Err(reason) => {
            return Err(ConfigError::new(format!(
                "\"{}\" is not an accepted repository URL: it {reason}",
                display_url(url)
            ))
            .with_code("cli.argument_invalid")
            .with_hint(
                "pass the repository as https://host/path, ssh://host/path, user@host:path or \
                 host/path, without a query, a fragment or a user on an https URL",
            )
            .with_next("lunar trust list")
            .into());
        }
    };
    // The commits that lunar.lock locks from the repository are checked
    // before anything is written.
    let checked = if features {
        let project = Project::load_without_lunar_vendor(&root)?;
        let home = Home::resolve(cli.home.as_deref(), &root, &project.config.general.home);
        Some((
            vendor::features_checked(&project, &home, &normalized)?,
            project,
        ))
    } else {
        None
    };
    let mut trust = Trust::load(&root)?;
    let mut outcome = trust.add(&normalized, plugins);
    if features {
        outcome = match (outcome, trust.add_features(&normalized)) {
            (Added::Added, _) => Added::Added,
            (Added::Unchanged, Added::Unchanged) => Added::Unchanged,
            _ => Added::Updated,
        };
    }
    if outcome != Added::Unchanged {
        // The flag covers the commits that were checked, and only them.
        if let Some((checked, project)) = &checked {
            vendor::features_still_locked(project, &normalized, checked)?;
        }
        trust.save(&root)?;
    }
    let checked = checked
        .map(|(checked, _)| checked.commits)
        .unwrap_or_default();
    let entry = trust.entry(&normalized);
    let level = entry.map(|e| e.plugins).unwrap_or_default();
    let has_features = entry.is_some_and(|e| e.features);
    let document = serde_json::json!({
        "schema_version": 1,
        "file": TRUST_FILE,
        "url": normalized,
        "plugins": level,
        "features": has_features,
        "checked": checked,
        "result": outcome,
    });
    out.emit(&document, || {
        let what = match outcome {
            Added::Added => "added to",
            Added::Updated => "updated in",
            Added::Unchanged => "already in",
        };
        let mut text = format!(
            "{normalized} (plugins {}) {what} {TRUST_FILE}\n{}",
            level.shown(),
            trust::level_notes([level])
        );
        for c in &checked {
            text.push_str(&format!(
                "note: commit {} of vendor {} is on {normalized} main\n",
                &c.commit[..c.commit.len().min(7)],
                display_url(&c.vendor)
            ));
        }
        if has_features {
            text.push_str(&format!("note: {normalized} {}\n", trust::PUTS_CODE));
        }
        text
    })?;
    Ok(EXIT_OK)
}

/// `lunar trust init`: writes trust.toml with every source that needs
/// trust now. In a terminal it lists them and asks once; without one (or
/// with `--json`) running it is the confirmation, and the list is printed.
pub(crate) fn cmd_trust_init(ctx: &Context, out: &Output) -> Result<u8> {
    let root = &ctx.project.root;
    if Trust::exists(root) {
        return Err(ConfigError::new(format!(
            "{TRUST_FILE} already exists; lunar trust init only writes a new one"
        ))
        .with_code("trust.exists")
        .with_hint("add a source to the existing file with `lunar trust add <url>`")
        .with_next("lunar trust list")
        .into());
    }
    let lock = Lock::load(root)?;
    let required = trust::required(&ctx.project, &lock);
    // A repository whose plugins lunar.lock locks gets the level they need,
    // and one that is a repository with features at its locked commit
    // `features = true`, once that commit is checked on the main branch of
    // its URL.
    let needed = trust::needed_levels(&required);
    let checked = vendor::init_features(&ctx.project, &ctx.home, &lock)?;
    for (url, why) in &checked.left_out {
        lunar_core::infra::progress::note(&format!(
            "{url} gets no features = true: {why}; check the repository, then run `{}`",
            trust::add_command_for(url, None, true)
        ));
    }
    let features = checked.granted;
    let mut trust = Trust::default();
    for r in &required {
        if let Some(normalized) = &r.normalized {
            trust.add(normalized, needed.get(normalized).copied());
            if features.contains(normalized) {
                trust.add_features(normalized);
            }
        }
    }
    trust.trusted.sort_by(|a, b| a.url.cmp(&b.url));
    // Only the URLs that cannot be trusted are left.
    trust::check(&ctx.project, &lock, &trust)?;
    let mut table = Table::new(&["URL", "KIND", "ID", "AT", "PLUGINS"]);
    for r in &required {
        let level = r.normalized.as_deref().and_then(|n| needed.get(n));
        table.row([
            r.normalized.clone().unwrap_or_default(),
            r.kind.to_string(),
            r.id.clone(),
            r.at.clone(),
            level.map_or("-", |l| l.shown()).to_string(),
        ]);
    }
    let mut notes = trust::level_notes(needed.values().copied());
    for url in &features {
        notes.push_str(&format!("note: {url} {}\n", trust::PUTS_CODE));
    }
    let count = trust.trusted.len();
    if count > 0
        && let Some(confirmer) = trust::confirmer()
    {
        let shown = format!(
            "{TRUST_FILE} would trust these sources:\n{}{notes}",
            table.render()
        );
        let question = format!("Write {TRUST_FILE} with these {count} source(s)? [y/N] ");
        if !confirmer.ask(&shown, &question) {
            return Err(trust::declined(TRUST_FILE, &[], &Default::default()).into());
        }
    }
    // The flag covers the commits that were checked, and only them.
    trust::features_still_locked(
        root,
        &lock,
        &features,
        &format!("{TRUST_FILE} was not written"),
        lunar_core::infra::error::invocation_or(|| "lunar trust init".to_string()),
    )?;
    trust.save(root)?;
    let document = serde_json::json!({
        "schema_version": 1,
        "file": TRUST_FILE,
        "trusted": trust.trusted,
    });
    out.emit(&document, || {
        let mut text = format!("wrote {TRUST_FILE} with {count} source(s)\n");
        if count > 0 {
            text.push_str(&table.render());
            text.push_str(&notes);
        }
        text
    })?;
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::interactive;

    #[test]
    fn only_a_terminal_without_json_is_asked() {
        assert!(interactive(false, true, true));
        assert!(!interactive(true, true, true));
        assert!(!interactive(false, false, true));
        assert!(!interactive(false, true, false));
    }
}
