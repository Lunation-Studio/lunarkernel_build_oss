// SPDX-License-Identifier: Apache-2.0
//! Index repositories: git repositories that list vendors and their
//! releases, so that a project can find a vendor and the commit of each
//! release (not the feature index of [`crate::build::index`]).
//!
//! An index repository has `index.toml` (what it allows), one
//! `vendors/<id>.toml` per vendor (written by people: URL, owners, release
//! tags, yanked releases) and one `derived/<id>.toml` per vendor (written
//! by `lunar index bless`: what each release's commit declares). What was
//! merged stays: `lunar index check --base <commit>` refuses a change to a
//! merged URL, release or derived row. The index is only data: what a
//! project trusts and what a plugin may do are read from the locked
//! commits themselves. The contract is `docs/en/spec/index.md`.
//!
//! A project reads indexes from a cache of lunar's user ([`cache`]): the
//! official index and the ones its lunar.toml names ([`catalog`]).

pub mod cache;
pub mod catalog;
mod check;
pub(crate) mod derive;
pub(crate) mod fetch;
pub mod format;
pub mod schema;
mod tree;

#[cfg(test)]
pub(crate) mod catalog_tests;
#[cfg(test)]
pub(crate) mod tests;

use std::time::Duration;

pub use check::{BlessReport, CheckReport, Checked, bless, check};

/// The official index, which every project reads first, as `lunar`; it
/// needs no trust.toml entry.
pub const OFFICIAL_INDEX: &str = "https://github.com/Lunation-Studio/lunarkernel_index_oss";
/// The name of the official index.
pub const OFFICIAL_NAME: &str = "lunar";

/// The file at the root of an index repository.
pub const INDEX_FILE: &str = "index.toml";
/// The directory of the entries, `<id>.toml` each.
pub const VENDORS_DIR: &str = "vendors";
/// The directory of the derived files, `<id>.toml` each.
pub const DERIVED_DIR: &str = "derived";

/// The most entries an index holds.
pub const MAX_ENTRIES: usize = 2000;
/// The largest file of an index, in bytes.
pub const MAX_FILE: u64 = 1 << 20;
/// The largest index (`index.toml`, `vendors/` and `derived/`), in bytes.
pub const MAX_TOTAL: u64 = 64 << 20;
/// The most plugins of one release.
pub const MAX_PLUGINS: usize = 256;
/// What one release may take to read from its remote: bytes of the
/// temporary repository, and time.
pub const FETCH_BYTES: u64 = 512 << 20;
pub const FETCH_TIME: Duration = Duration::from_secs(5 * 60);

/// Which URL git asks for an entry's URL: the URL itself, except in the
/// tests of this crate, which stand local repositories in for remotes.
/// The tests also give a smaller [`FETCH_BYTES`].
#[derive(Debug, Default)]
pub(crate) struct Remotes {
    #[cfg(test)]
    map: std::collections::BTreeMap<String, String>,
    #[cfg(test)]
    bytes: Option<u64>,
}

impl Remotes {
    pub(crate) fn transport<'a>(&'a self, url: &'a str) -> &'a str {
        // A URL that a test does not stand a repository in for is one
        // that cannot be reached: the tests never use the network.
        #[cfg(test)]
        return self
            .map
            .get(url)
            .map_or("file:///nonexistent/index-test-remote", String::as_str);
        #[cfg(not(test))]
        url
    }

    /// Stands the repository at `path` in for `url`.
    #[cfg(test)]
    pub(crate) fn stand_in(&mut self, url: &str, path: &std::path::Path) {
        self.map
            .insert(url.to_string(), format!("file://{}", path.display()));
    }

    /// The bytes a release may take to fetch.
    pub(crate) fn fetch_bytes(&self) -> u64 {
        #[cfg(test)]
        if let Some(bytes) = self.bytes {
            return bytes;
        }
        FETCH_BYTES
    }
}
