// SPDX-License-Identifier: Apache-2.0
//! The hand-over to the pinned lunar: when `lunar.lock [lunar]` pins
//! another lunar than this one and `lunar tool install` installed that one
//! into the project for lunar's user, the project's commands run there,
//! with the same arguments, standard streams and exit code.
//!
//! It runs after the project root is found and before anything else of
//! the project is read, for the commands that check the pin
//! (`Context::load`, `Context::load_untrusted`, `lunar sources diff`): not
//! for `lunar lock --tool`, `lunar tool ...` and the commands that load no
//! project (`init`, `doctor`, `fmt`, `schema`, `--help`, `--version`).
//! `--allow-tool-mismatch` never hands over.
//!
//! Only a lunar built from the build repository that the lock pins now
//! runs (the record names it), and a repository other than lunar's own
//! must be in trust.toml at `plugins = "host"` now, as when it was
//! installed: a revoked fork is not started.
//!
//! The lunar it starts carries `LUNAR_DELEGATED=<commit>`; such a lunar
//! never hands over again, and goes on only when the lock pins exactly it.
//! Anything that keeps the hand-over from its check (no record, another
//! repository, a binary that differs from it) leaves the command to the
//! pin check, which stops it with `lock.tool_mismatch`.

use std::ffi::OsString;
use std::fs::{self, File};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Command;

use anyhow::Result;

use crate::Cli;
use lunar_core::ConfigError;
use lunar_core::config::lock::LOCK_FILE;
use lunar_core::config::trust::{self, PluginLevel, TRUST_FILE, Trust};
use lunar_core::infra::error::location;
use lunar_core::infra::report::display_text;
use lunar_core::tool::installed::{self, Found, Refused};
use lunar_core::tool::pin::{self, Pin};
use lunar_core::tool::{self, Identity, OFFICIAL_URL};

/// Set on the lunar that a hand-over starts, to the pinned commit.
pub(crate) const DELEGATED_ENV: &str = "LUNAR_DELEGATED";

fn mismatch(problem: String) -> ConfigError {
    ConfigError::new(problem)
        .with_at(location(LOCK_FILE, None, Some("lunar")))
        .with_code("lock.tool_mismatch")
}

/// What this lunar found when another one handed over to it: it goes on
/// only when the lock pins exactly it.
fn handed_over(pin: Option<&Pin>, running: &Identity, from: &OsString) -> Result<()> {
    if pin.is_some_and(|pin| pin.is(running)) {
        return Ok(());
    }
    let pinned = pin.map_or_else(
        || "the lock pins no lunar".to_string(),
        |pin| format!("the lock pins {} at {}", pin.version, pin.commit),
    );
    Err(mismatch(format!(
        "{LOCK_FILE} [lunar]: another lunar handed this command over ({DELEGATED_ENV}={}) to this lunar, {} at {}, but {pinned}",
        from.to_string_lossy(),
        running.version,
        running.describe(),
    ))
    .with_why("a lunar that another one starts for the pinned commit runs only when the lock still pins it, and never hands over again")
    .with_hint("run the command again; if the lock changed meanwhile, install the lunar it pins now")
    .with_next("lunar tool install")
    .into())
}

/// Hands the command over to the pinned lunar of the project `root` when
/// that is due and possible; returns when this lunar goes on itself.
pub(crate) fn maybe(cli: &Cli, root: &Path) -> Result<()> {
    if cli.allow_tool_mismatch {
        return Ok(());
    }
    let delegated = std::env::var_os(DELEGATED_ENV);
    let pin = match pin::read_lock(root) {
        Ok(pin) => pin,
        // The full load reports what is wrong with the lock.
        Err(_) if delegated.is_none() => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let running = tool::running();
    if let Some(from) = &delegated {
        return handed_over(pin.as_ref(), &running, from);
    }
    let Some(pin) = pin.filter(|pin| !pin.is(&running)) else {
        return Ok(());
    };
    if !Path::new("/proc/self/fd").is_dir() {
        lunar_core::infra::progress::warn(
            "/proc is not mounted, so lunar cannot hand over to an installed lunar",
        );
        return Ok(());
    }
    let root = fs::canonicalize(root)?;
    let url = pin.url.as_deref().unwrap_or(OFFICIAL_URL);
    let Ok(normalized) = trust::normalize(url) else {
        // The full load reports the url.
        return Ok(());
    };
    if let Some(why) = untrusted(&root, url, &normalized) {
        lunar_core::infra::progress::warn(&format!(
            "lunar does not hand over to an installed lunar: the pinned build repository {normalized} {why}"
        ));
        return Ok(());
    }
    match installed::find(&root, &normalized, &pin.commit) {
        Ok(Found::NotInstalled) => Ok(()),
        Ok(Found::Verified(file)) => exec(&file, &pin),
        Err(Refused::Record(reason)) => {
            lunar_core::infra::progress::warn(&format!(
                "lunar does not hand over to an installed lunar: the record of installed lunars cannot be used: {reason}"
            ));
            Ok(())
        }
        Err(Refused::Binary(reason)) => Err(mismatch(format!(
            "{LOCK_FILE} [lunar]: the lock pins {} at {}, and the lunar installed for it at {} is not the one `lunar tool install` recorded: {reason}",
            pin.version,
            pin.commit,
            root.join(installed::relative_binary(&pin.commit)).display()
        ))
        .with_why("lunar hands a command over only to a binary that `lunar tool install` built and recorded for lunar's user, unchanged since")
        .with_hint("install the pinned lunar again, or pin this lunar with `lunar lock --tool`")
        .with_next("lunar tool install")
        .with_next("lunar lock --tool")
        .into()),
    }
}

/// Why the build repository `url` (normalized: `normalized`) may not run
/// now: one other than lunar's own needs an entry of trust.toml at
/// `plugins = "host"`, read as it is now. `None` when it may.
fn untrusted(root: &Path, url: &str, normalized: &str) -> Option<String> {
    if trust::is_default("tool", url) {
        return None;
    }
    match Trust::load(root) {
        Err(err) => Some(format!(
            "cannot be checked against {TRUST_FILE}: {}",
            display_text(&err.to_string())
        )),
        Ok(trust) => match trust.entry(normalized) {
            Some(entry) if entry.plugins == PluginLevel::Host => None,
            Some(entry) => Some(format!(
                "is in {TRUST_FILE} at plugins = \"{}\", not \"host\"",
                entry.plugins
            )),
            None => Some(format!("is not in {TRUST_FILE}")),
        },
    }
}

/// Runs the checked binary `file` in place of this lunar: the open file
/// itself (`/proc/self/fd/<fd>`), with this lunar's argv[0], arguments and
/// environment, and `LUNAR_DELEGATED`. Returns only when it cannot start.
fn exec(file: &File, pin: &Pin) -> Result<()> {
    let program = format!("/proc/self/fd/{}", file.as_raw_fd());
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_else(|| "lunar".into());
    let err = Command::new(&program)
        .arg0(arg0)
        .args(args)
        .env(DELEGATED_ENV, &pin.commit)
        .exec();
    Err(mismatch(format!(
        "{LOCK_FILE} [lunar]: the lock pins {} at {}, and lunar cannot start the lunar installed for it: {err}",
        pin.version, pin.commit
    ))
    .with_hint("install the pinned lunar again, or pin this lunar with `lunar lock --tool`")
    .with_next("lunar tool install")
    .with_next("lunar lock --tool")
    .into())
}
