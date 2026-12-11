// SPDX-License-Identifier: Apache-2.0
//! What lunar brings itself rather than reading from a project: the
//! templates compiled into the binary (runtime files and the files of a
//! new project) and its identity. A lunar binary reads nothing from the
//! build checkout it was compiled in, so it runs the same anywhere.

pub mod install;
pub mod installed;
pub mod pin;
pub mod plugin_template;
pub mod project_template;
pub mod registry;
pub mod template;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

/// The build repository lunar is built from: lunar's own default for
/// `lunar.lock [lunar] url`, which needs no trust.toml entry. Another
/// repository is set with `lunar.toml [tool] url` and needs an entry at
/// `plugins = "host"`, since `lunar tool install` builds and runs it.
pub const OFFICIAL_URL: &str = "https://github.com/Lunation-Studio/lunarkernel_build_oss";

/// Which lunar is running: its Cargo version, the build commit it was
/// compiled from and whether the tool's files differed from that commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub version: String,
    /// `None` when the binary was compiled outside a git checkout.
    pub commit: Option<String>,
    pub dirty: bool,
}

impl Identity {
    /// The identity from the values the CLI's build script embeds
    /// (`LUNAR_TOOL_COMMIT`, `LUNAR_TOOL_DIRTY`): an empty commit is
    /// unknown, and an unknown dirty state counts as dirty.
    pub fn from_build(version: &str, commit: &str, dirty: &str) -> Self {
        Self {
            version: version.to_string(),
            commit: (!commit.is_empty()).then(|| commit.to_string()),
            dirty: dirty != "0",
        }
    }

    /// `commit`, with ` (modified)` when dirty, or `unknown commit`.
    pub fn describe(&self) -> String {
        let commit = self.commit.as_deref().unwrap_or("unknown commit");
        if self.dirty {
            format!("{commit} (modified)")
        } else {
            commit.to_string()
        }
    }
}

/// What `build.json` records of the tool under `tool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolRecord {
    #[serde(flatten)]
    pub identity: Identity,
    /// The build went ahead with `--allow-tool-mismatch` although
    /// `lunar.lock [lunar]` pins another tool.
    pub mismatch: bool,
}

static RUNNING: OnceLock<Identity> = OnceLock::new();
static MISMATCH: AtomicBool = AtomicBool::new(false);

/// Sets the running tool once at start-up; later calls are ignored.
pub fn set_running(identity: Identity) {
    let _ = RUNNING.set(identity);
}

/// The running tool as [`set_running`] set it; an unknown, modified
/// development build when nothing set it (unit tests, the library alone).
pub fn running() -> Identity {
    RUNNING
        .get()
        .cloned()
        .unwrap_or_else(|| Identity::from_build(env!("CARGO_PKG_VERSION"), "", ""))
}

/// Records that this command goes ahead although `lunar.lock [lunar]`
/// pins another tool (`--allow-tool-mismatch`).
pub fn set_mismatch() {
    MISMATCH.store(true, Ordering::Relaxed);
}

/// Whether this run goes ahead although the lock pins another lunar
/// (`--allow-tool-mismatch`).
pub fn mismatch() -> bool {
    MISMATCH.load(Ordering::Relaxed)
}

/// The running tool and whether it differs from the pinned one, for
/// `build.json`.
pub fn current() -> ToolRecord {
    ToolRecord {
        identity: running(),
        mismatch: MISMATCH.load(Ordering::Relaxed),
    }
}
